use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use img2omezarr::convert::config::{
    CompressionCodec, CompressionSettings, ConversionSettings, ConvertJob, Downsampling,
    NgffVersion, OutputTarget, ReaderChoice, ResolutionPolicy, SeriesSelection, UploadTarget,
};
use img2omezarr::convert::positions::{
    self, GridSpec, GridStep, LengthUnit, PositionSettings, StageAxes,
};
use img2omezarr::convert::progress::ProgressSink;

#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Convert(ConvertArgs),
    Batch(BatchArgs),
    Inspect(InspectArgs),
    /// Write tile positions into existing OME-Zarr images (only their
    /// zarr.json/.zattrs; no chunk data). See docs/tile-positions.md.
    SetPositions(SetPositionsArgs),
    /// Upgrade an existing img2omezarr OST recording to OME-Zarr 0.6 without
    /// rewriting acquired arrays or chunk assets.
    MigrateOst06(MigrateOst06Args),
}

#[derive(Debug, Parser)]
struct MigrateOst06Args {
    recording: PathBuf,
    /// Inspect and validate the transaction without writing anything.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Parser)]
struct ConvertArgs {
    input: PathBuf,
    output: PathBuf,
    #[arg(long)]
    upload_local: bool,
    #[arg(long)]
    s3_region: Option<String>,
    #[arg(long)]
    s3_endpoint: Option<String>,
    #[command(flatten)]
    settings: SettingsArgs,
    #[command(flatten)]
    positions: PositionArgs,
    /// Write no tile translation (the attributes record that).
    #[arg(long, conflicts_with_all = ["positions", "overlap", "pitch", "stage_axes"])]
    no_positions: bool,
}

#[derive(Debug, Parser)]
struct BatchArgs {
    #[arg(long)]
    output_dir: PathBuf,
    #[arg(long)]
    upload_local: bool,
    #[arg(long)]
    s3_region: Option<String>,
    #[arg(long)]
    s3_endpoint: Option<String>,
    inputs: Vec<PathBuf>,
    #[command(flatten)]
    settings: SettingsArgs,
    #[command(flatten)]
    positions: PositionArgs,
    /// Write no tile translations (the attributes record that).
    #[arg(long, conflicts_with_all = ["positions", "overlap", "pitch", "stage_axes"])]
    no_positions: bool,
}

#[derive(Debug, Parser)]
struct SetPositionsArgs {
    /// OME-Zarr images (or bioformats2raw collections, one tile per series).
    #[arg(required = true)]
    images: Vec<PathBuf>,
    #[command(flatten)]
    positions: PositionArgs,
    /// Read positions from the files the images were converted from, in
    /// DIR, matched by name (or grid index): their LaVision metadata. Only
    /// each file's first TIFF directory is read.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["positions", "overlap", "pitch"])]
    from_originals: Option<PathBuf>,
    /// With --from-originals: only files whose name matches REGEX.
    #[arg(long, value_name = "REGEX", requires = "from_originals")]
    originals_match: Option<String>,
    /// Print the positions without writing them.
    #[arg(long)]
    dry_run: bool,
}

/// Where tile positions come from (docs/tile-positions.md). Without
/// `--positions` or `--overlap`/`--pitch`, `convert` uses the reader's OME
/// Plane/StageLabel positions.
#[derive(Debug, Clone, clap::Args)]
struct PositionArgs {
    /// A CSV table of positions: header `image,series,z,y,x,unit`.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["overlap", "pitch"])]
    positions: Option<PathBuf>,
    /// Grid source: a regex with named groups `row` and `col`; the last
    /// match in each name counts. Default: `<row> x <column>`, as in
    /// tile_03x04 and [03 x 04].
    #[arg(long, value_name = "REGEX", requires = "grid_unit")]
    grid_pattern: Option<String>,
    /// Grid source: the overlap of neighbouring tiles, ROW,COLUMN (one value
    /// for both), in --grid-unit.
    #[arg(
        long,
        value_name = "ROW,COLUMN",
        conflicts_with = "pitch",
        requires = "grid_unit"
    )]
    overlap: Option<String>,
    /// Grid source: the distance between neighbouring tiles, ROW,COLUMN (one
    /// value for both), in --grid-unit.
    #[arg(long, value_name = "ROW,COLUMN", requires = "grid_unit")]
    pitch: Option<String>,
    /// The unit of --overlap/--pitch: voxel (level-0 voxels) or a length
    /// (micrometer, um, nm, mm, ...).
    #[arg(long, value_name = "UNIT")]
    grid_unit: Option<String>,
    /// The image axes rows and columns run along, with signs.
    #[arg(long, value_name = "AXES", default_value = "y,x")]
    grid_axes: String,
    /// For image axes x,y,z, the stage axis (signed) that gives each, e.g.
    /// x,-y,z. Default: the source's own (x,y,z for OME planes and tables,
    /// x,-y,-z for LaVision).
    #[arg(long, value_name = "AXES")]
    stage_axes: Option<String>,
    /// Write positions that fail the sanity checks (duplicates, gaps,
    /// overlaps beyond the tile).
    #[arg(long)]
    force: bool,
}

impl PositionArgs {
    fn to_settings(&self, disabled: bool) -> anyhow::Result<PositionSettings> {
        let step = match (&self.overlap, &self.pitch) {
            (Some(overlap), None) => Some(GridStep::Overlap(pair(overlap, "--overlap")?)),
            (None, Some(pitch)) => Some(GridStep::Pitch(pair(pitch, "--pitch")?)),
            (None, None) if self.grid_pattern.is_some() => {
                anyhow::bail!("--grid-pattern needs --overlap or --pitch")
            }
            _ => None,
        };
        let grid = step
            .map(|step| {
                let unit = self
                    .grid_unit
                    .as_deref()
                    .expect("clap requires --grid-unit");
                GridSpec::new(
                    self.grid_pattern.as_deref(),
                    step,
                    LengthUnit::parse(unit)?,
                    Some(&self.grid_axes),
                )
            })
            .transpose()?;
        if grid.is_none() && self.grid_unit.is_some() {
            anyhow::bail!("--grid-unit is for --overlap or --pitch");
        }
        Ok(PositionSettings {
            table: self.positions.clone(),
            grid,
            stage_axes: self
                .stage_axes
                .as_deref()
                .map(StageAxes::parse)
                .transpose()?,
            force: self.force,
            disabled,
            originals: None,
        })
    }
}

/// `A,B`, or one value for both.
fn pair(text: &str, flag: &str) -> anyhow::Result<[f64; 2]> {
    let values = text
        .split(',')
        .map(|part| part.trim().parse::<f64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| anyhow::anyhow!("{flag} takes ROW,COLUMN numbers, got `{text}`"))?;
    match values.as_slice() {
        [both] => Ok([*both, *both]),
        [row, column] => Ok([*row, *column]),
        _ => anyhow::bail!("{flag} takes one or two numbers, got `{text}`"),
    }
}

#[derive(Debug, Parser)]
struct InspectArgs {
    input: PathBuf,
    #[arg(long, default_value = "json")]
    format: InspectFormatArg,
}

#[derive(Debug, Clone, Parser)]
struct SettingsArgs {
    #[arg(long, default_value = "0.5")]
    ngff_version: NgffArg,
    #[arg(long, default_value = "all")]
    series: String,
    #[arg(long, default_value_t = 64)]
    tile_width: usize,
    #[arg(long, default_value_t = 64)]
    tile_height: usize,
    #[arg(long, default_value_t = 32)]
    chunk_depth: usize,
    /// Generate exactly this many levels (no source pyramid reuse).
    #[arg(long)]
    resolutions: Option<usize>,
    /// Pyramid levels: `reuse` copies the levels a source stores (Imaris
    /// ResolutionLevels, pyramidal TIFF, ...) and generates only coarser ones
    /// it lacks; `generate` computes every level from level zero.
    #[arg(long, value_enum, default_value = "reuse")]
    source_pyramid: SourcePyramidArg,
    /// Same as `--source-pyramid reuse` (the default).
    #[arg(long, hide = true)]
    use_existing_resolutions: bool,
    /// Do not chunk level zero and stored levels like the source; use
    /// --tile-width/--tile-height/--chunk-depth everywhere.
    #[arg(long)]
    no_source_chunks: bool,
    /// Decode every chunk again right after writing it and compare it with
    /// the source; fail on any difference. Writes a `conversion.json`
    /// receipt with per level/channel sha256 digests into the store.
    #[arg(long)]
    verify: bool,
    /// `auto` uses a native reader where there is one (Imaris .ims HDF5),
    /// else Bio-Formats; `bioformats` always uses Bio-Formats.
    #[arg(long, value_enum, default_value = "auto")]
    reader: ReaderArg,
    #[arg(long, default_value_t = 256)]
    target_min_size: u32,
    #[arg(long, default_value = "zstd")]
    compression: CompressionArg,
    #[arg(long, default_value = "average")]
    downsampling: DownsamplingArg,
    #[arg(long, default_value_t = 3)]
    compression_level: i32,
    /// Total reader/chunk worker budget, shared across inputs. Defaults to all available cores; 1 is serial.
    #[arg(long)]
    workers: Option<usize>,
    #[arg(long)]
    overwrite: bool,
    #[arg(long)]
    no_omero: bool,
    #[arg(long)]
    no_ome_xml: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum NgffArg {
    #[value(name = "0.6")]
    V06,
    #[value(name = "0.5")]
    V05,
    #[value(name = "0.4")]
    V04,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SourcePyramidArg {
    Reuse,
    Generate,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ReaderArg {
    Auto,
    Bioformats,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CompressionArg {
    Zstd,
    Blosc,
    None,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DownsamplingArg {
    Nearest,
    Average,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum InspectFormatArg {
    Json,
    Markdown,
}

impl From<NgffArg> for NgffVersion {
    fn from(value: NgffArg) -> Self {
        match value {
            NgffArg::V06 => Self::V06,
            NgffArg::V05 => Self::V05,
            NgffArg::V04 => Self::V04,
        }
    }
}

impl SettingsArgs {
    fn to_settings(&self) -> anyhow::Result<ConversionSettings> {
        let series = if self.series.eq_ignore_ascii_case("all") {
            SeriesSelection::All
        } else {
            let indices = self
                .series
                .split(',')
                .map(|part| part.trim().parse::<usize>())
                .collect::<Result<Vec<_>, _>>()?;
            SeriesSelection::Indices(indices)
        };
        Ok(ConversionSettings {
            ngff_version: self.ngff_version.into(),
            series,
            tile_width: self.tile_width,
            tile_height: self.tile_height,
            chunk_depth: self.chunk_depth,
            resolution_policy: if let Some(resolutions) = self.resolutions {
                ResolutionPolicy::ExplicitLevels(resolutions)
            } else if self.source_pyramid == SourcePyramidArg::Reuse
                || self.use_existing_resolutions
            {
                ResolutionPolicy::ExistingOrTargetMinSize(self.target_min_size)
            } else {
                ResolutionPolicy::TargetMinSize(self.target_min_size)
            },
            source_chunks: !self.no_source_chunks,
            verify: self.verify,
            reader: match self.reader {
                ReaderArg::Auto => ReaderChoice::Auto,
                ReaderArg::Bioformats => ReaderChoice::Bioformats,
            },
            compression: CompressionSettings {
                codec: match self.compression {
                    CompressionArg::Zstd => CompressionCodec::Zstd,
                    CompressionArg::Blosc => CompressionCodec::Blosc,
                    CompressionArg::None => CompressionCodec::None,
                },
                level: match self.compression {
                    CompressionArg::Zstd | CompressionArg::Blosc => Some(self.compression_level),
                    CompressionArg::None => None,
                },
            },
            downsampling: match self.downsampling {
                DownsamplingArg::Nearest => Downsampling::Nearest,
                DownsamplingArg::Average => Downsampling::Average,
            },
            overwrite: self.overwrite,
            write_omero_metadata: !self.no_omero,
            write_ome_xml: !self.no_ome_xml,
            max_workers: self.workers.unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(1)
            }),
            ..ConversionSettings::default()
        })
    }
}

struct CliProgress;

impl ProgressSink for CliProgress {
    fn job_started(&self, _index: usize, input: &std::path::Path) {
        eprintln!("converting {}", input.display());
    }

    fn series_started(&self, series: usize, levels: usize, chunks: usize) {
        eprintln!("series {series}: {levels} levels, {chunks} chunks");
    }

    fn chunk_finished(&self, series: usize, level: usize, done: usize, total: usize) {
        eprintln!("series {series} level {level}: {done}/{total}");
    }

    fn job_finished(&self, _index: usize, output: &std::path::Path) {
        eprintln!("wrote {}", output.display());
    }

    fn message(&self, message: &str) {
        eprintln!("warning: {message}");
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init()
        .ok();
    let cli = Cli::parse();
    match cli.command {
        Command::Convert(args) => {
            let mut settings = args.settings.to_settings()?;
            settings.positions = args.positions.to_settings(args.no_positions)?;
            let output = output_target(
                args.output,
                args.upload_local,
                args.s3_region.as_deref(),
                args.s3_endpoint.as_deref(),
            )?;
            img2omezarr::convert::convert_many(
                vec![ConvertJob {
                    input: args.input,
                    output,
                }],
                settings,
                CliProgress,
            )?;
        }
        Command::Batch(args) => {
            let mut settings = args.settings.to_settings()?;
            settings.positions = args.positions.to_settings(args.no_positions)?;
            let jobs = args
                .inputs
                .into_iter()
                .map(|input| {
                    let stem = if img2omezarr::convert::ost::is_ost_input(&input) {
                        img2omezarr::convert::ost::recording_name(&input)
                    } else {
                        input
                            .file_stem()
                            .and_then(|stem| stem.to_str())
                            .unwrap_or("image")
                            .to_string()
                    };
                    let output = args.output_dir.join(format!("{stem}.ome.zarr"));
                    Ok(ConvertJob {
                        input,
                        output: output_target(
                            output,
                            args.upload_local,
                            args.s3_region.as_deref(),
                            args.s3_endpoint.as_deref(),
                        )?,
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            img2omezarr::convert::convert_many(jobs, settings, CliProgress)?;
        }
        Command::Inspect(args) => inspect_input(&args.input, args.format)?,
        Command::SetPositions(args) => set_positions(&args)?,
        Command::MigrateOst06(args) => println!(
            "{}",
            serde_json::to_string_pretty(&img2omezarr::convert::ost::migrate::migrate_recording(
                &args.recording,
                args.dry_run,
            )?)?
        ),
    }
    Ok(())
}

fn set_positions(args: &SetPositionsArgs) -> anyhow::Result<()> {
    let mut settings = args.positions.to_settings(false)?;
    settings.originals = args
        .from_originals
        .as_ref()
        .map(|dir| -> anyhow::Result<_> {
            Ok(positions::Originals {
                dir: dir.clone(),
                matching: args
                    .originals_match
                    .as_deref()
                    .map(regex::Regex::new)
                    .transpose()?,
            })
        })
        .transpose()?;
    let placed =
        positions::zarr::set_positions(&args.images, &settings, args.dry_run, &|message| {
            eprintln!("warning: {message}");
        })?;
    for (image, placement) in &placed {
        let unit = image.tile.units[2].as_deref().unwrap_or("(no unit)");
        let translation = placement
            .translation
            .map(|t| format!("z {} y {} x {} {unit}", t[0], t[1], t[2]))
            .unwrap_or_else(|| "none".to_string());
        println!(
            "{}: {translation} ({})",
            image.tile.label(),
            placement.source
        );
    }
    Ok(())
}

fn inspect_input(input: &std::path::Path, format: InspectFormatArg) -> anyhow::Result<()> {
    let report = inspect_report(input)?;
    match format {
        InspectFormatArg::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        InspectFormatArg::Markdown => print_inspect_markdown(&report),
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct InspectReport {
    input: String,
    series_count: usize,
    series: Vec<InspectSeries>,
}

#[derive(serde::Serialize)]
struct InspectSeries {
    index: usize,
    size_x: u32,
    size_y: u32,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    pixel_type: String,
    bits_per_pixel: u16,
    image_count: u32,
    dimension_order: String,
    is_rgb: bool,
    physical_size_x: Option<String>,
    physical_size_y: Option<String>,
    physical_size_z: Option<String>,
    pyramid_levels: usize,
}

fn inspect_report(input: &std::path::Path) -> anyhow::Result<InspectReport> {
    if img2omezarr::convert::ost::is_ost_input(input) {
        return inspect_ost_report(input);
    }
    let mut source = img2omezarr::convert::reader::BioformatsImageSource::open(input)?;
    eprintln!("reader: {}", source.reader_name());
    let series_count = source.series_count();
    let mut series = Vec::with_capacity(series_count);
    let ome_metadata = source.ome_metadata();
    for index in 0..series_count {
        source.set_series(index)?;
        source.set_resolution(0)?;
        let meta = source.metadata();
        let image = ome_metadata.as_ref().and_then(|ome| ome.images.get(index));
        series.push(InspectSeries {
            index,
            size_x: meta.size_x,
            size_y: meta.size_y,
            size_z: meta.size_z,
            size_c: meta.size_c,
            size_t: meta.size_t,
            pixel_type: format!("{:?}", meta.pixel_type),
            bits_per_pixel: meta.bits_per_pixel,
            image_count: meta.image_count,
            dimension_order: format!("{:?}", meta.dimension_order),
            is_rgb: meta.is_rgb,
            physical_size_x: physical_size_value(
                image.and_then(|image| image.physical_size_x),
                &meta,
                &["physicalSizeX", "physical_size_x"],
            ),
            physical_size_y: physical_size_value(
                image.and_then(|image| image.physical_size_y),
                &meta,
                &["physicalSizeY", "physical_size_y"],
            ),
            physical_size_z: physical_size_value(
                image.and_then(|image| image.physical_size_z),
                &meta,
                &["physicalSizeZ", "physical_size_z"],
            ),
            pyramid_levels: source.resolution_count(),
        });
    }
    Ok(InspectReport {
        input: input.display().to_string(),
        series_count,
        series,
    })
}

/// One series per OST channel, as `convert` writes them.
fn inspect_ost_report(input: &std::path::Path) -> anyhow::Result<InspectReport> {
    let (recording, images) = img2omezarr::convert::ost::inspect_ost(input)?;
    for note in &recording.notes {
        eprintln!("warning: {note}");
    }
    let series = images
        .iter()
        .enumerate()
        .map(|(index, image)| InspectSeries {
            index,
            size_x: image.size_x as u32,
            size_y: image.size_y as u32,
            size_z: image.layout.size_z as u32,
            size_c: 1,
            size_t: image.layout.frames.len() as u32,
            pixel_type: format!("{:?}", image.pixel_type),
            bits_per_pixel: (image.pixel_type.bytes_per_sample() * 8) as u16,
            image_count: image
                .layout
                .slices
                .iter()
                .map(|slices| slices.len() as u32)
                .sum(),
            dimension_order: format!("OST channel {}", image.layout.channel.id),
            is_rgb: false,
            physical_size_x: image.resolution[0].map(|value| value.to_string()),
            physical_size_y: image.resolution[1].map(|value| value.to_string()),
            physical_size_z: image.resolution[2].map(|value| value.to_string()),
            pyramid_levels: 1,
        })
        .collect::<Vec<_>>();
    Ok(InspectReport {
        input: input.display().to_string(),
        series_count: series.len(),
        series,
    })
}

fn physical_size_value(
    ome_value: Option<f64>,
    meta: &bioformats_rs::ImageMetadata,
    keys: &[&str],
) -> Option<String> {
    ome_value.map(|value| value.to_string()).or_else(|| {
        keys.iter()
            .find_map(|key| meta.series_metadata.get(*key))
            .map(|value| format!("{value:?}"))
    })
}

fn print_inspect_markdown(report: &InspectReport) {
    println!("| Series | Dimensions | C | Z | T | Pixel type | Physical sizes | Pyramid levels |");
    println!("| --- | --- | --- | --- | --- | --- | --- | --- |");
    for series in &report.series {
        let physical_sizes = format!(
            "X={}, Y={}, Z={}",
            series.physical_size_x.as_deref().unwrap_or("none"),
            series.physical_size_y.as_deref().unwrap_or("none"),
            series.physical_size_z.as_deref().unwrap_or("none")
        );
        println!(
            "| {} | {} x {} | {} | {} | {} | {} {}-bit | {} | {} |",
            series.index,
            series.size_x,
            series.size_y,
            series.size_c,
            series.size_z,
            series.size_t,
            series.pixel_type,
            series.bits_per_pixel,
            physical_sizes,
            series.pyramid_levels
        );
    }
}

fn output_target(
    path: PathBuf,
    upload_local: bool,
    s3_region: Option<&str>,
    s3_endpoint: Option<&str>,
) -> anyhow::Result<OutputTarget> {
    #[cfg(feature = "upload-s3")]
    if let Some(target) = s3_output_target(&path, s3_region, s3_endpoint)? {
        return Ok(target);
    }
    reject_s3_flags(s3_region, s3_endpoint)?;
    if upload_local {
        Ok(OutputTarget::Upload(UploadTarget::Local(path)))
    } else {
        Ok(OutputTarget::Local(path))
    }
}

#[cfg(feature = "upload-s3")]
fn s3_output_target(
    path: &std::path::Path,
    s3_region: Option<&str>,
    s3_endpoint: Option<&str>,
) -> anyhow::Result<Option<OutputTarget>> {
    let value = path.to_string_lossy();
    let Some(rest) = value.strip_prefix("s3://") else {
        return Ok(None);
    };
    let (bucket, prefix) = rest
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("S3 output must be s3://bucket/prefix"))?;
    if bucket.is_empty() || prefix.is_empty() {
        anyhow::bail!("S3 output must be s3://bucket/prefix");
    }
    Ok(Some(OutputTarget::Upload(UploadTarget::S3 {
        bucket: bucket.to_string(),
        prefix: prefix.trim_matches('/').to_string(),
        region: s3_region.map(str::to_string).or_else(|| {
            std::env::var("AWS_REGION")
                .ok()
                .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
        }),
        endpoint: s3_endpoint
            .map(str::to_string)
            .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok()),
        credentials: None,
    })))
}

#[cfg(not(feature = "upload-s3"))]
fn reject_s3_flags(s3_region: Option<&str>, s3_endpoint: Option<&str>) -> anyhow::Result<()> {
    if s3_region.is_some() || s3_endpoint.is_some() {
        anyhow::bail!("S3 flags require building with --features upload-s3");
    }
    Ok(())
}

#[cfg(feature = "upload-s3")]
fn reject_s3_flags(_s3_region: Option<&str>, _s3_endpoint: Option<&str>) -> anyhow::Result<()> {
    Ok(())
}
