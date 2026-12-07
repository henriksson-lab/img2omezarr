//! OST recording -> OME-Zarr: one multiscale image per channel under a
//! bioformats2raw-style root (`docs/ost.md`).
//!
//! Work is one (channel, frame) stack at a time: a worker reads and decodes
//! every slice of the frame, writes its level-zero chunks, then derives and
//! writes the coarser levels from the stack it holds. Frames are independent,
//! so `--workers` stacks are in flight and memory stays at about that many
//! stacks whatever the recording length.
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bioformats_rs::PixelType;
use rayon::prelude::*;
use serde_json::{json, Map, Value};
use zarrs::array::Array as ZarrArray;
use zarrs::filesystem::FilesystemStore;

use super::store::OstStore;
use super::{read_layout, recording_name, ChannelLayout, RecordingLayout};
use crate::convert::axes::{chunks, shape, tczyx_axes, Axis, AxisKind};
use crate::convert::config::{ConversionSettings, Downsampling, NgffVersion, ResolutionPolicy};
use crate::convert::downsample::{downsample_bytes, reduce_depth_bytes};
use crate::convert::metadata::{ome_group_attributes, root_attributes};
use crate::convert::planner::{plan_volume_resolutions, ResolutionLevel};
use crate::convert::progress::ProgressSink;
use crate::convert::verify::{check_region, StreamDigest, Verifier};
use crate::convert::writer::{
    axis_names, create_array, prepare_output, validate_version_settings, write_group,
};

/// Where the verbatim `rmd.ostxml` is copied, relative to the output root.
pub const METADATA_FILE: &str = "OST/rmd.ostxml";

/// One decoded slice.
#[derive(Debug, Clone, PartialEq)]
pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub pixel_type: PixelType,
    /// Samples in row order; 16-bit samples little-endian.
    pub bytes: Vec<u8>,
    /// The file held colour, converted to luma.
    pub converted_to_luma: bool,
}

/// A channel's image, as it will be written.
#[derive(Debug, Clone)]
pub struct OstImage {
    pub layout: ChannelLayout,
    pub size_x: usize,
    pub size_y: usize,
    pub pixel_type: PixelType,
    /// µm per voxel (x, y, z); `None` when `rmd.ostxml` lacks it.
    pub resolution: [Option<f64>; 3],
}

impl OstImage {
    fn spacing(&self) -> [f64; 3] {
        self.resolution.map(|value| value.unwrap_or(1.0))
    }

    fn calibrated(&self) -> bool {
        self.resolution.iter().all(Option::is_some)
    }

    fn plane_bytes(&self) -> usize {
        self.size_x * self.size_y * self.pixel_type.bytes_per_sample()
    }
}

/// The recording's images without converting it (`inspect`).
pub fn inspect_ost(input: &Path) -> anyhow::Result<(RecordingLayout, Vec<OstImage>)> {
    let mut store = OstStore::open(input)?;
    let layout = read_layout(&mut store)?;
    let images = probe_images(&mut store, &layout)?;
    Ok((layout, images))
}

pub fn write_ost_omezarr<P: ProgressSink>(
    input: &Path,
    output: &Path,
    settings: &ConversionSettings,
    progress: &P,
) -> anyhow::Result<Vec<usize>> {
    let local = settings.verify.then(Verifier::default);
    write_ost_omezarr_verified(input, output, settings, progress, local.as_ref())
}

/// [`write_ost_omezarr`] that checks every chunk and records digests in
/// `verifier` (with `settings.verify`).
pub fn write_ost_omezarr_verified<P: ProgressSink>(
    input: &Path,
    output: &Path,
    settings: &ConversionSettings,
    progress: &P,
    verifier: Option<&Verifier>,
) -> anyhow::Result<Vec<usize>> {
    validate_version_settings(settings)?;
    let verifier = verifier.filter(|_| settings.verify);
    let mut source = OstStore::open(input)?;
    let recording = read_layout(&mut source)?;
    for note in &recording.notes {
        progress.message(note);
    }
    let images = probe_images(&mut source, &recording)?;

    prepare_output(output, settings.overwrite)?;
    let store = Arc::new(FilesystemStore::new(output)?);
    let name = recording_name(input);
    let version = settings.ngff_version;
    let paths: Vec<String> = images
        .iter()
        .map(|image| image.layout.path.clone())
        .collect();

    let mut root = if version == NgffVersion::V06 {
        recording_scene_attributes(&images)
    } else {
        root_attributes(version)
    };
    root["img2omezarr"] = json!({ "ost": recording_attributes(&name, &recording, &images) });
    write_group(&store, "/", root, version)?;
    write_group(
        &store,
        "/OME",
        if version == NgffVersion::V06 {
            json!({"ome":{"version":"0.6"}})
        } else {
            ome_group_attributes(version, &paths)
        },
        version,
    )?;
    write_group(
        &store,
        "/OST",
        json!({ "img2omezarr": { "ost": {
            "description": "rmd.ostxml of the source recording, copied byte for byte",
            "file": "rmd.ostxml",
        }}}),
        version,
    )?;
    std::fs::write(output.join(METADATA_FILE), source.read("rmd.ostxml")?)?;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(settings.max_workers.max(1))
        .build()?;
    let mut written = Vec::with_capacity(images.len());
    for (index, image) in images.iter().enumerate() {
        write_image(
            &pool, &source, &store, output, &name, index, image, settings, progress, verifier,
        )?;
        written.push(index);
    }
    Ok(written)
}

/// Each channel's size and pixel type, from its first readable slice.
fn probe_images(
    store: &mut OstStore,
    recording: &RecordingLayout,
) -> anyhow::Result<Vec<OstImage>> {
    let mut images = Vec::with_capacity(recording.channels.len());
    for layout in &recording.channels {
        let mut first = None;
        let mut last_error = None;
        for file in layout
            .slices
            .iter()
            .flat_map(|slices| slices.values())
            .take(16)
        {
            match store
                .read(file)
                .and_then(|bytes| decode_slice(&bytes, file))
            {
                Ok(plane) => {
                    first = Some(plane);
                    break;
                }
                Err(err) => last_error = Some(err),
            }
        }
        let Some(plane) = first else {
            return Err(last_error
                .unwrap_or_else(|| anyhow::anyhow!("no slices"))
                .context(format!("channel {}: no readable slice", layout.channel.id)));
        };
        images.push(OstImage {
            size_x: plane.width,
            size_y: plane.height,
            pixel_type: plane.pixel_type,
            resolution: [
                layout.channel.number("resX"),
                layout.channel.number("resY"),
                layout.channel.number("resZ"),
            ],
            layout: layout.clone(),
        });
    }
    Ok(images)
}

/// Decode one slice file to a single-channel plane.
pub fn decode_slice(bytes: &[u8], name: &str) -> anyhow::Result<Plane> {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "jpg" || ext == "jpeg" {
        use zune_core::bytestream::ZCursor;
        use zune_core::colorspace::ColorSpace;
        use zune_core::options::DecoderOptions;

        let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::Luma);
        let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
        let pixels = decoder
            .decode()
            .map_err(|err| anyhow::anyhow!("{name}: {err:?}"))?;
        let info = decoder
            .info()
            .ok_or_else(|| anyhow::anyhow!("{name}: no JPEG header"))?;
        let converted = decoder
            .input_colorspace()
            .is_some_and(|space| space.num_components() > 1);
        let (width, height) = (usize::from(info.width), usize::from(info.height));
        if pixels.len() != width * height {
            anyhow::bail!(
                "{name}: decoded {} samples for {width}x{height}",
                pixels.len()
            );
        }
        return Ok(Plane {
            width,
            height,
            pixel_type: PixelType::Uint8,
            bytes: pixels,
            converted_to_luma: converted,
        });
    }
    let format = match ext.as_str() {
        "png" => image::ImageFormat::Png,
        "tif" | "tiff" => {
            if let Some(plane) = decode_grey_tiff(bytes, name)? {
                return Ok(plane);
            }
            image::ImageFormat::Tiff
        }
        _ => anyhow::bail!("{name}: unsupported slice format"),
    };
    let decoded = image::load_from_memory_with_format(bytes, format)
        .map_err(|err| anyhow::anyhow!("{name}: {err}"))?;
    let (width, height) = (decoded.width() as usize, decoded.height() as usize);
    let sixteen = matches!(
        decoded.color(),
        image::ColorType::L16
            | image::ColorType::La16
            | image::ColorType::Rgb16
            | image::ColorType::Rgba16
    );
    let converted = decoded.color().channel_count() > 2;
    let (pixel_type, bytes) = if sixteen {
        let samples = decoded.into_luma16().into_raw();
        (
            PixelType::Uint16,
            samples
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        )
    } else {
        (PixelType::Uint8, decoded.into_luma8().into_raw())
    };
    Ok(Plane {
        width,
        height,
        pixel_type,
        bytes,
        converted_to_luma: converted,
    })
}

/// A greyscale TIFF of any sample type, as stored: Endrov writes derived
/// channels (projections, indices) as float32 or int32. `None` for colour.
fn decode_grey_tiff(bytes: &[u8], name: &str) -> anyhow::Result<Option<Plane>> {
    use tiff::decoder::{Decoder, DecodingResult};

    let error = |err: tiff::TiffError| anyhow::anyhow!("{name}: {err}");
    let mut decoder = Decoder::new(std::io::Cursor::new(bytes)).map_err(error)?;
    if !matches!(
        decoder.colortype().map_err(error)?,
        tiff::ColorType::Gray(_)
    ) {
        return Ok(None);
    }
    let (width, height) = decoder.dimensions().map_err(error)?;
    macro_rules! le {
        ($values:expr) => {
            $values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        };
    }
    let (pixel_type, bytes): (PixelType, Vec<u8>) = match decoder.read_image().map_err(error)? {
        DecodingResult::U8(values) => (PixelType::Uint8, values),
        DecodingResult::I8(values) => (PixelType::Int8, values.iter().map(|&v| v as u8).collect()),
        DecodingResult::U16(values) => (PixelType::Uint16, le!(values)),
        DecodingResult::I16(values) => (PixelType::Int16, le!(values)),
        DecodingResult::U32(values) => (PixelType::Uint32, le!(values)),
        DecodingResult::I32(values) => (PixelType::Int32, le!(values)),
        DecodingResult::F32(values) => (PixelType::Float32, le!(values)),
        DecodingResult::F64(values) => (PixelType::Float64, le!(values)),
        _ => anyhow::bail!("{name}: unsupported TIFF sample type"),
    };
    let (width, height) = (width as usize, height as usize);
    if bytes.len() != width * height * pixel_type.bytes_per_sample() {
        anyhow::bail!(
            "{name}: {} bytes for a {width}x{height} {pixel_type:?} plane",
            bytes.len()
        );
    }
    Ok(Some(Plane {
        width,
        height,
        pixel_type,
        bytes,
        converted_to_luma: false,
    }))
}

#[allow(clippy::too_many_arguments)]
fn write_image<P: ProgressSink>(
    pool: &rayon::ThreadPool,
    source: &OstStore,
    store: &Arc<FilesystemStore>,
    output: &Path,
    recording: &str,
    index: usize,
    image: &OstImage,
    settings: &ConversionSettings,
    progress: &P,
    verifier: Option<&Verifier>,
) -> anyhow::Result<()> {
    let layout = &image.layout;
    let size_t = layout.frames.len();
    let size_z = layout.size_z.max(1);
    let policy = match settings.resolution_policy {
        // OST stores no pyramid of its own.
        ResolutionPolicy::ExistingOrTargetMinSize(min) => ResolutionPolicy::TargetMinSize(min),
        policy => policy,
    };
    let levels = plan_volume_resolutions(
        image.size_x,
        image.size_y,
        size_z,
        image.spacing(),
        policy,
        1,
    );
    let axes_for = |level: &ResolutionLevel| {
        tczyx_axes(
            size_t,
            1,
            level.size_z,
            level.size_y,
            level.size_x,
            settings.tile_height,
            settings.tile_width,
            settings.chunk_depth,
        )
    };
    let base_axes = axes_for(&levels[0]);
    let mut arrays = Vec::with_capacity(levels.len());
    let mut chunks_per_frame = Vec::with_capacity(levels.len());
    for level in &levels {
        let axes = axes_for(level);
        let node = format!("/{}/{}", layout.path, level.index);
        create_array(
            store,
            &node,
            &shape(&axes),
            &chunks(&axes),
            &axis_names(&axes),
            image.pixel_type,
            true,
            settings,
        )?;
        let grid: usize = axes[2..]
            .iter()
            .map(|axis| axis.length.div_ceil(axis.chunk))
            .product();
        chunks_per_frame.push(grid);
        arrays.push((ZarrArray::open(store.clone(), &node)?, axes));
    }
    let total_chunks = size_t * chunks_per_frame.iter().sum::<usize>();
    progress.series_started(index, levels.len(), total_chunks);

    let histogram = Mutex::new(Histogram::new(image.pixel_type));
    let bad_planes = Mutex::new(Vec::<Value>::new());
    let converted = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    pool.install(|| {
        (0..size_t).into_par_iter().try_for_each_init(
            || source.clone(),
            |source, t| -> anyhow::Result<()> {
                if progress.is_cancelled() {
                    anyhow::bail!("conversion cancelled");
                }
                let stack = read_stack(source, image, t, &bad_planes, &converted, progress);
                let mut local = Histogram::new(image.pixel_type);
                local.observe(&stack, image.pixel_type);
                histogram
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .merge(&local);
                for ((level, (array, axes)), grid) in
                    levels.iter().zip(&arrays).zip(&chunks_per_frame)
                {
                    let bytes = level_bytes(&stack, image, size_z, level, settings.downsampling);
                    let check = verifier.map(|verifier| FrameCheck {
                        verifier,
                        array_dir: output.join(&layout.path).join(level.index.to_string()),
                        image: &layout.path,
                        level: level.index,
                    });
                    write_frame_chunks(array, axes, t, &bytes, image.pixel_type, check)?;
                    let finished = done.fetch_add(*grid, Ordering::SeqCst) + grid;
                    progress.chunk_finished(index, level.index, finished, total_chunks);
                }
                Ok(())
            },
        )
    })?;

    let mut bad_planes = bad_planes.into_inner().unwrap_or_else(|e| e.into_inner());
    bad_planes.sort_by_key(|plane| (plane["t"].as_u64(), plane["z"].as_u64()));
    let window = histogram
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .window();
    let attrs = image_attributes(
        settings,
        recording,
        image,
        &base_axes,
        &levels,
        window,
        &bad_planes,
        converted.load(Ordering::SeqCst),
    );
    if settings.ngff_version == NgffVersion::V06 {
        write_time_coordinates(store, layout, settings)?;
    }
    write_group(
        store,
        &format!("/{}", layout.path),
        attrs,
        settings.ngff_version,
    )?;
    Ok(())
}

fn recording_scene_attributes(images: &[OstImage]) -> Value {
    let axes = json!([
        {"name":"t", "type":"time", "unit":"second", "discrete":false},
        {"name":"c", "type":"channel", "discrete":true},
        {"name":"z", "type":"space", "unit":"micrometer", "discrete":false},
        {"name":"y", "type":"space", "unit":"micrometer", "discrete":false},
        {"name":"x", "type":"space", "unit":"micrometer", "discrete":false}
    ]);
    let transforms = images
        .iter()
        .filter(|image| derived_reason(image).is_none())
        .map(|image| {
            json!({
                "type":"identity",
                "input":{"path":image.layout.path, "name":"physical"},
                "output":{"name":"recording"}
            })
        })
        .collect::<Vec<_>>();
    json!({"ome": {
        "version":"0.6",
        "scene": {
            "coordinateSystems":[{"name":"recording", "axes":axes}],
            "coordinateTransformations":transforms
        }
    }})
}

fn write_time_coordinates(
    store: &Arc<FilesystemStore>,
    layout: &ChannelLayout,
    settings: &ConversionSettings,
) -> anyhow::Result<()> {
    let group_path = format!("{}/coordinateTransformations/time", layout.path);
    let array_path = format!("{group_path}/0");
    let length = layout.frames.len();
    create_array(
        store,
        &format!("/{array_path}"),
        &[length, 1],
        &[length.max(1), 1],
        &["t".into(), "coordinate".into()],
        PixelType::Float64,
        true,
        settings,
    )?;
    let array = ZarrArray::open(store.clone(), &format!("/{array_path}"))?;
    let values = layout
        .frames
        .iter()
        .map(|frame| *frame as f64)
        .collect::<Vec<_>>();
    array.store_chunk(&[0, 0], &values[..])?;
    write_group(
        store,
        &format!("/{group_path}"),
        json!({"ome": {
            "version":"0.6",
            "multiscales":[{
                "name":"exact acquired stack times",
                "coordinateSystems":[{"name":"time_coordinates", "axes":[
                    {"name":"t", "type":"time", "unit":"second", "discrete":false},
                    {"name":"coordinate", "type":"coordinate", "discrete":true}
                ]}],
                "datasets":[{
                    "path":"0",
                    "coordinateTransformations":[{
                        "type":"scale", "scale":[1.0],
                        "input":{"path":"0"}, "output":{"name":"time_coordinates"}
                    }]
                }]
            }]
        }}),
        NgffVersion::V06,
    )
}

/// The frame's (z, y, x) stack. Missing slices stay 0; unreadable ones too,
/// recorded in `bad_planes`.
fn read_stack<P: ProgressSink>(
    source: &mut OstStore,
    image: &OstImage,
    t: usize,
    bad_planes: &Mutex<Vec<Value>>,
    converted: &AtomicUsize,
    progress: &P,
) -> Vec<u8> {
    let plane_bytes = image.plane_bytes();
    let mut stack = vec![0u8; plane_bytes * image.layout.size_z.max(1)];
    for (&z, file) in &image.layout.slices[t] {
        let plane = source
            .read(file)
            .and_then(|bytes| decode_slice(&bytes, file));
        let problem = match plane {
            Ok(plane)
                if plane.width == image.size_x
                    && plane.height == image.size_y
                    && plane.pixel_type == image.pixel_type =>
            {
                stack[z * plane_bytes..(z + 1) * plane_bytes].copy_from_slice(&plane.bytes);
                if plane.converted_to_luma {
                    converted.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            Ok(plane) => format!(
                "{}x{} {:?}, expected {}x{} {:?}",
                plane.width,
                plane.height,
                plane.pixel_type,
                image.size_x,
                image.size_y,
                image.pixel_type
            ),
            Err(err) => err.to_string(),
        };
        progress.message(&format!("{file}: {problem}; written as 0"));
        bad_planes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(json!({ "t": t, "z": z, "file": file, "problem": problem }));
    }
    stack
}

/// `level`'s (z, y, x) samples from a level-zero stack: each plane block
/// downsampled in XY, then its `scale_z` planes reduced, as the Bio-Formats
/// path generates levels.
fn level_bytes<'a>(
    stack: &'a [u8],
    image: &OstImage,
    size_z: usize,
    level: &ResolutionLevel,
    method: Downsampling,
) -> std::borrow::Cow<'a, [u8]> {
    let (scale_xy, scale_z) = (level.scale_x.max(1) as usize, level.scale_z.max(1) as usize);
    if scale_xy == 1 && scale_z == 1 {
        return std::borrow::Cow::Borrowed(stack);
    }
    let plane_bytes = image.plane_bytes();
    let bps = image.pixel_type.bytes_per_sample();
    let level_plane = level.size_x * level.size_y;
    let mut out = Vec::with_capacity(level_plane * level.size_z * bps);
    for z0 in (0..size_z).step_by(scale_z) {
        let depth = scale_z.min(size_z - z0);
        let mut block = Vec::with_capacity(level_plane * depth * bps);
        for z in z0..z0 + depth {
            let plane = &stack[z * plane_bytes..(z + 1) * plane_bytes];
            if scale_xy == 1 {
                block.extend_from_slice(plane);
            } else {
                block.extend(downsample_bytes(
                    plane,
                    image.size_x,
                    image.size_y,
                    image.pixel_type,
                    true,
                    scale_xy,
                    method,
                ));
            }
        }
        out.extend(reduce_depth_bytes(
            &block,
            level_plane,
            depth,
            image.pixel_type,
            true,
            method,
        ));
    }
    std::borrow::Cow::Owned(out)
}

/// Where `--verify` decodes a frame's chunks again and records their digests.
struct FrameCheck<'a> {
    verifier: &'a Verifier,
    array_dir: std::path::PathBuf,
    image: &'a str,
    level: usize,
}

/// Store every chunk of frame `t`. Each frame's chunks belong to it alone
/// (the t chunk is 1), so workers never share a chunk.
fn write_frame_chunks(
    array: &ZarrArray<FilesystemStore>,
    axes: &[Axis],
    t: usize,
    bytes: &[u8],
    pixel_type: PixelType,
    check: Option<FrameCheck<'_>>,
) -> anyhow::Result<()> {
    let mut digest = StreamDigest::default();
    let bps = pixel_type.bytes_per_sample();
    let [size_z, size_y, size_x] = [axes[2].length, axes[3].length, axes[4].length];
    let [chunk_z, chunk_y, chunk_x] = [axes[2].chunk, axes[3].chunk, axes[4].chunk];
    let mut chunk = vec![0u8; chunk_z * chunk_y * chunk_x * bps];
    for cz in 0..size_z.div_ceil(chunk_z) {
        for cy in 0..size_y.div_ceil(chunk_y) {
            for cx in 0..size_x.div_ceil(chunk_x) {
                chunk.fill(0);
                let (z0, y0, x0) = (cz * chunk_z, cy * chunk_y, cx * chunk_x);
                let width = chunk_x.min(size_x - x0) * bps;
                for dz in 0..chunk_z.min(size_z - z0) {
                    for dy in 0..chunk_y.min(size_y - y0) {
                        let src = (((z0 + dz) * size_y + y0 + dy) * size_x + x0) * bps;
                        let dst = (dz * chunk_y + dy) * chunk_x * bps;
                        chunk[dst..dst + width].copy_from_slice(&bytes[src..src + width]);
                    }
                }
                let indices = [t as u64, 0, cz as u64, cy as u64, cx as u64];
                macro_rules! store {
                    ($ty:ty) => {{
                        let samples: Vec<$ty> = chunk
                            .chunks_exact(std::mem::size_of::<$ty>())
                            .map(|bytes| {
                                <$ty>::from_le_bytes(bytes.try_into().expect("sample width"))
                            })
                            .collect();
                        array.store_chunk(&indices, &samples[..])?
                    }};
                }
                match pixel_type {
                    PixelType::Bit | PixelType::Uint8 => array.store_chunk(&indices, &chunk[..])?,
                    PixelType::Int8 => store!(i8),
                    PixelType::Uint16 => store!(u16),
                    PixelType::Int16 => store!(i16),
                    PixelType::Uint32 => store!(u32),
                    PixelType::Int32 => store!(i32),
                    PixelType::Float32 => store!(f32),
                    PixelType::Float64 => store!(f64),
                }
                if let Some(check) = &check {
                    // The valid region, without the chunk's edge padding.
                    let size = [
                        chunk_z.min(size_z - z0),
                        chunk_y.min(size_y - y0),
                        width / bps,
                    ];
                    let mut valid = Vec::with_capacity(size.iter().product::<usize>() * bps);
                    for dz in 0..size[0] {
                        for dy in 0..size[1] {
                            let at = (dz * chunk_y + dy) * chunk_x * bps;
                            valid.extend_from_slice(&chunk[at..at + width]);
                        }
                    }
                    let checked = check_region(
                        &check.array_dir,
                        &[t as u64, 0, z0 as u64, y0 as u64, x0 as u64],
                        &[1, 1, size[0] as u64, size[1] as u64, size[2] as u64],
                        pixel_type,
                        true,
                        &valid,
                    )?;
                    check.verifier.chunk_checked();
                    digest.update(&checked, bps);
                }
            }
        }
    }
    if let Some(check) = check {
        check
            .verifier
            .push(digest.finish(check.image, check.level, t, 0));
    }
    Ok(())
}

/// Exact per-value counts of 8- and 16-bit unsigned samples: unlike the
/// sampled statistics of the Bio-Formats path, every sample counts. Other
/// sample types (Endrov's float32/int32 derived channels) keep their finite
/// bounds only, which become the window.
#[derive(Debug, Clone)]
struct Histogram {
    counts: Vec<u64>,
    min: f64,
    max: f64,
}

impl Histogram {
    fn new(pixel_type: PixelType) -> Self {
        let bins = match pixel_type {
            PixelType::Uint16 => 65_536,
            PixelType::Uint8 | PixelType::Bit => 256,
            _ => 0,
        };
        Self {
            counts: vec![0; bins],
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }

    fn observe(&mut self, bytes: &[u8], pixel_type: PixelType) {
        macro_rules! bounds {
            ($ty:ty) => {
                for sample in bytes.chunks_exact(std::mem::size_of::<$ty>()) {
                    let value =
                        <$ty>::from_le_bytes(sample.try_into().expect("sample width")) as f64;
                    if value.is_finite() {
                        self.min = self.min.min(value);
                        self.max = self.max.max(value);
                    }
                }
            };
        }
        match pixel_type {
            PixelType::Uint8 | PixelType::Bit => {
                for &value in bytes {
                    self.counts[usize::from(value)] += 1;
                }
            }
            PixelType::Uint16 => {
                for pair in bytes.chunks_exact(2) {
                    self.counts[usize::from(u16::from_le_bytes([pair[0], pair[1]]))] += 1;
                }
            }
            PixelType::Int8 => bounds!(i8),
            PixelType::Int16 => bounds!(i16),
            PixelType::Uint32 => bounds!(u32),
            PixelType::Int32 => bounds!(i32),
            PixelType::Float32 => bounds!(f32),
            PixelType::Float64 => bounds!(f64),
        }
    }

    fn merge(&mut self, other: &Self) {
        for (count, add) in self.counts.iter_mut().zip(&other.counts) {
            *count += add;
        }
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    /// (min, max, start, end): observed bounds and Fiji/ImageJ's 256-bin
    /// auto-contrast window, the rule the Bio-Formats path applies.
    fn window(&self) -> [f64; 4] {
        if self.counts.is_empty() {
            return if self.min <= self.max {
                [self.min, self.max, self.min, self.max]
            } else {
                [0.0, 1.0, 0.0, 1.0]
            };
        }
        let min = self.counts.iter().position(|&count| count > 0);
        let max = self.counts.iter().rposition(|&count| count > 0);
        let (Some(min), Some(max)) = (min, max) else {
            let top = (self.counts.len() - 1) as f64;
            return [0.0, top, 0.0, top];
        };
        let (min, max) = (min as f64, max as f64);
        if min >= max {
            return [min, max, min, max];
        }
        let mut bins = [0u64; 256];
        let width = (max - min) / 256.0;
        for (value, &count) in self.counts.iter().enumerate() {
            if count > 0 {
                let bin = (((value as f64 - min) / width).floor() as usize).min(255);
                bins[bin] += count;
            }
        }
        let total: u64 = bins.iter().sum();
        let (limit, threshold) = (total / 10, total / 5000);
        let hits: Vec<usize> = bins
            .iter()
            .enumerate()
            .filter(|(_, count)| **count <= limit && **count > threshold)
            .map(|(index, _)| index)
            .collect();
        match (hits.first(), hits.last()) {
            (Some(first), Some(last)) if first < last => [
                min,
                max,
                min + *first as f64 * width,
                min + *last as f64 * width,
            ],
            _ => [min, max, min, max],
        }
    }
}

/// The level-0 origin in µm, and where it came from. OST 3.3 writes
/// `dispXum`..; older files `dispX`.., in voxels, scaled by the channel
/// resolution. Endrov loads `disp*um` into the inverse (world-to-stack)
/// matrix with a negation and then inverts that matrix, so the persisted
/// value is the world displacement: `world = image_coordinate * res + disp`.
/// This follows EvChannel.loadMetadata + EvStack.setDisplacement in Endrov,
/// rather than inferring a sign from one recording.
fn displacement_um(
    channel: &super::rmd::OstChannel,
    spacing: [f64; 3],
) -> ([f64; 3], &'static str) {
    let axes = ["X", "Y", "Z"];
    let um = axes.map(|axis| channel.finite(&format!("disp{axis}um")));
    if um.iter().any(Option::is_some) {
        // `+ 0.0` turns -0.0 into 0.0.
        return (
            um.map(|value| value.unwrap_or(0.0) + 0.0),
            "(dispXum, dispYum, dispZum)",
        );
    }
    let voxels = axes.map(|axis| channel.finite(&format!("disp{axis}")));
    if voxels.iter().any(Option::is_some) {
        let mut origin = [0.0; 3];
        for axis in 0..3 {
            origin[axis] = voxels[axis].unwrap_or(0.0) * spacing[axis] + 0.0;
        }
        return (origin, "(dispX, dispY, dispZ) voxels x resolution");
    }
    ([0.0; 3], "none")
}

/// Endrov analysis products stored as channels (projections, index maps,
/// expression cubes) rather than acquired images: a non-camera sample type,
/// a slice directory not named after the channel, or a projection-style name.
pub fn derived_reason(image: &OstImage) -> Option<&'static str> {
    let id = image.layout.channel.id.to_ascii_lowercase();
    if !matches!(image.pixel_type, PixelType::Uint8 | PixelType::Uint16) {
        Some("non-camera sample type")
    } else if image.layout.blob_dir != format!("blob-ch{}", image.layout.channel.id) {
        Some("slice directory is not blob-ch<channel id>")
    } else if ["max", "sum", "proj", "mean"]
        .iter()
        .any(|suffix| id.ends_with(suffix))
        || id.starts_with("ind")
    {
        Some("projection or index channel name")
    } else {
        None
    }
}

/// The interval written as the t scale: the median frame-id step.
fn median_step(frames: &[i64]) -> Option<f64> {
    let mut steps: Vec<i64> = frames.windows(2).map(|pair| pair[1] - pair[0]).collect();
    if steps.is_empty() {
        return None;
    }
    steps.sort_unstable();
    Some(steps[steps.len() / 2] as f64)
}

fn display_color(channel: &str) -> &'static str {
    let upper = channel.to_ascii_uppercase();
    if upper.contains("GFP") || upper.contains("YFP") {
        "00FF00"
    } else if upper.contains("RFP") || upper.contains("CHERRY") || upper.contains("TOMATO") {
        "FF0000"
    } else if upper.contains("CFP") || upper.contains("DAPI") || upper.contains("BFP") {
        "0000FF"
    } else {
        "FFFFFF"
    }
}

/// Per-frame metadata as columns (index = t): `frame`, then every `<frame>`
/// field, `null` where a frame lacks it.
fn frame_table(layout: &ChannelLayout) -> Value {
    let mut keys: Vec<String> = Vec::new();
    for frame in &layout.frames {
        if let Some(values) = layout.channel.frames.get(frame) {
            for key in values.keys() {
                if !keys.contains(key) {
                    keys.push(key.clone());
                }
            }
        }
    }
    let mut table = Map::new();
    table.insert("frame".into(), json!(layout.frames));
    for key in keys {
        let column: Vec<Value> = layout
            .frames
            .iter()
            .map(|frame| {
                layout
                    .channel
                    .frames
                    .get(frame)
                    .and_then(|values| values.get(&key))
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect();
        table.insert(key, Value::Array(column));
    }
    table.insert(
        "slices".into(),
        json!(layout
            .slices
            .iter()
            .map(|slices| slices.len())
            .collect::<Vec<_>>()),
    );
    Value::Object(table)
}

#[allow(clippy::too_many_arguments)]
fn image_attributes(
    settings: &ConversionSettings,
    recording: &str,
    image: &OstImage,
    axes: &[Axis],
    levels: &[ResolutionLevel],
    window: [f64; 4],
    bad_planes: &[Value],
    converted: usize,
) -> Value {
    let layout = &image.layout;
    let channel = &layout.channel;
    let spacing = image.spacing();
    let (displacement, displacement_source) = displacement_um(channel, spacing);
    let time_step = median_step(&layout.frames);
    let first_frame = layout.frames.first().copied().unwrap_or(0) as f64;
    let calibrated = image.calibrated();
    let axes_json: Vec<Value> = axes
        .iter()
        .map(|axis| {
            let mut value = json!({
                "name": axis.name.as_str(),
                "type": match axis.name.kind() {
                    AxisKind::Time => "time",
                    AxisKind::Channel => "channel",
                    AxisKind::Space => "space",
                },
            });
            if matches!(axis.name.kind(), AxisKind::Time) {
                value["unit"] = json!("second");
            }
            if calibrated && matches!(axis.name.kind(), AxisKind::Space) {
                value["unit"] = json!("micrometer");
            }
            value["discrete"] = json!(matches!(axis.name.kind(), AxisKind::Channel));
            value
        })
        .collect();
    let datasets: Vec<Value> = levels
        .iter()
        .map(|level| {
            let factors = [level.scale_x, level.scale_y, level.scale_z].map(f64::from);
            let mut scale = Vec::with_capacity(axes.len());
            let mut translation = Vec::with_capacity(axes.len());
            for axis in axes {
                let (pitch, factor, origin) = match axis.name.as_str() {
                    "t" => {
                        if settings.ngff_version == NgffVersion::V06 {
                            scale.push(1.0);
                            translation.push(0.0);
                        } else {
                            scale.push(time_step.unwrap_or(1.0));
                            translation.push(first_frame);
                        }
                        continue;
                    }
                    "x" => (spacing[0], factors[0], displacement[0]),
                    "y" => (spacing[1], factors[1], displacement[1]),
                    "z" => (spacing[2], factors[2], displacement[2]),
                    _ => {
                        scale.push(1.0);
                        translation.push(0.0);
                        continue;
                    }
                };
                scale.push(pitch * factor);
                // Average blocks are centred on their level-zero voxels.
                let centre = if settings.downsampling == Downsampling::Average {
                    (factor - 1.0) * pitch / 2.0
                } else {
                    0.0
                };
                let pixel_centre = if matches!(axis.name.as_str(), "x" | "y") {
                    pitch / 2.0
                } else {
                    0.0
                };
                translation.push(origin + pixel_centre + centre);
            }
            if settings.ngff_version == NgffVersion::V06 {
                json!({
                    "path": level.index.to_string(),
                    "coordinateTransformations": [{
                        "type":"sequence",
                        "input":{"path":level.index.to_string()},
                        "output":{"name":"native"},
                        "transformations":[
                            {"type":"scale", "scale":scale},
                            {"type":"translation", "translation":translation}
                        ]
                    }]
                })
            } else {
                json!({
                    "path": level.index.to_string(),
                    "coordinateTransformations": [
                        { "type": "scale", "scale": scale },
                        { "type": "translation", "translation": translation },
                    ],
                })
            }
        })
        .collect();
    let method = match settings.downsampling {
        Downsampling::Nearest => "img2omezarr nearest-neighbor byte downsampling",
        Downsampling::Average => "img2omezarr average downsampling",
    };
    let multiscale = if settings.ngff_version == NgffVersion::V06 {
        json!({
            "name":format!("{recording}/{}", channel.id),
            "coordinateSystems":[
                {"name":"physical", "axes":axes_json.clone()},
                {"name":"native", "axes":axes_json}
            ],
            "datasets":datasets,
            "coordinateTransformations":[{
                "type":"byDimension",
                "input":{"name":"native"},
                "output":{"name":"physical"},
                "transformations":[
                    {"transformation":{"type":"coordinates", "path":"coordinateTransformations/time"}, "inputAxes":[0], "outputAxes":[0]},
                    {"transformation":{"type":"identity"}, "inputAxes":[1,2,3,4], "outputAxes":[1,2,3,4]}
                ]
            }],
            "metadata": {
                "method":method,
                "generated_coordinate_convention":"voxel-centres-v1",
                "edge_policy":"partial blocks average available samples on the nominal regular grid",
                "version":env!("CARGO_PKG_VERSION")
            }
        })
    } else {
        json!({
            "name":format!("{recording}/{}", channel.id),
            "axes":axes_json,
            "datasets":datasets,
            "metadata": {
                "method":method,
                "generated_coordinate_convention":"voxel-centres-v1",
                "edge_policy":"partial blocks average available samples on the nominal regular grid",
                "version":env!("CARGO_PKG_VERSION")
            }
        })
    };
    let mut ome = json!({
        "version": settings.ngff_version.as_str(),
        "multiscales": [multiscale]
    });
    if settings.write_omero_metadata {
        let [min, max, start, end] = window;
        ome["omero"] = json!({
            "rdefs": {
                "defaultT": 0,
                "defaultZ": layout.size_z / 2,
                "model": "greyscale",
            },
            "channels": [{
                "active": true,
                "coefficient": 1,
                "color": display_color(&channel.id),
                "family": "linear",
                "inverted": false,
                "label": channel.id,
                "window": { "start": start, "end": end, "min": min, "max": max },
            }],
        });
    }
    let missing: Vec<[usize; 2]> = layout.missing_planes();
    let derived = derived_reason(image);
    let mut ost = json!({
        "channel": channel.id,
        "derived": derived.is_some(),
        "derived_reason": derived,
        "imageset": channel.imageset,
        "blob": layout.blob_dir,
        "slice_formats": layout.extensions,
        "time": {
            "t_coordinate": "frame id (Endrov's frame time, seconds; the f= of lineage annotations); t index i is frames.frame[i]",
            "wall_clock": "frames.timestamp, Unix seconds, when rmd.ostxml records it",
            "scale_is_median_frame_step": settings.ngff_version != NgffVersion::V06,
            "exact_coordinate_array": (settings.ngff_version == NgffVersion::V06).then_some("coordinateTransformations/time"),
        },
        "frames": frame_table(layout),
        "metadata": channel.data,
        "resolution_um": {
            "x": image.resolution[0],
            "y": image.resolution[1],
            "z": image.resolution[2],
        },
        "displacement_um": {
            "x": displacement[0],
            "y": displacement[1],
            "z": displacement[2],
            "source": displacement_source,
        },
        "missing_planes": missing,
        "unreadable_planes": bad_planes,
    });
    if converted > 0 {
        ost["planes_converted_to_luma"] = json!(converted);
    }
    json!({ "ome": ome, "img2omezarr": { "ost": ost } })
}

fn recording_attributes(name: &str, recording: &RecordingLayout, images: &[OstImage]) -> Value {
    let metadata = &recording.metadata;
    json!({
        "recording": name,
        "ost_version": metadata.version,
        "metadata_file": METADATA_FILE,
        "imageset": metadata.imageset,
        "images": images.iter().map(|image| json!({
            "path": image.layout.path,
            "channel": image.layout.channel.id,
            "derived": derived_reason(image).is_some(),
            "frames": image.layout.frames.len(),
            "first_frame": image.layout.frames.first(),
            "last_frame": image.layout.frames.last(),
            "shape_tczyx": [
                image.layout.frames.len(), 1, image.layout.size_z, image.size_y, image.size_x
            ],
            "pixel_type": format!("{:?}", image.pixel_type).to_ascii_lowercase(),
        })).collect::<Vec<_>>(),
        "objects": metadata.objects.iter().map(|object| json!({
            "type": object.kind,
            "id": object.id,
            "parents": object.parents,
        })).collect::<Vec<_>>(),
        "notes": recording.notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_window_matches_the_sampled_rule_on_all_samples() {
        let mut histogram = Histogram::new(PixelType::Uint8);
        let mut values = vec![0u8];
        values.extend((0..20_000).map(|i| (40 + i % 161) as u8));
        values.push(255);
        histogram.observe(&values, PixelType::Uint8);
        let [min, max, start, end] = histogram.window();
        assert_eq!((min, max), (0.0, 255.0));
        assert!((39.0..=41.0).contains(&start), "{start}");
        assert!((199.0..=201.0).contains(&end), "{end}");
        assert_eq!(
            Histogram::new(PixelType::Uint8).window(),
            [0.0, 255.0, 0.0, 255.0]
        );
    }

    #[test]
    fn displacement_prefers_micrometres_and_scales_voxels() {
        let mut channel = super::super::rmd::OstChannel::default();
        assert_eq!(displacement_um(&channel, [0.5, 0.5, 2.0]).0, [0.0; 3]);
        channel.data.insert("dispX".into(), json!(4));
        channel.data.insert("dispZ".into(), json!(1));
        assert_eq!(
            displacement_um(&channel, [0.5, 0.5, 2.0]).0,
            [2.0, 0.0, 2.0]
        );
        channel.data.insert("dispXum".into(), json!(-0.0));
        channel.data.insert("dispYum".into(), json!(1.5));
        let (origin, source) = displacement_um(&channel, [0.5, 0.5, 2.0]);
        assert_eq!(origin, [0.0, 1.5, 0.0]);
        assert!(origin[0].is_sign_positive());
        assert!(source.contains("dispXum"));
    }

    #[test]
    fn endrov_analysis_channels_are_derived() {
        let image = |id: &str, blob: &str, pixel_type| OstImage {
            layout: ChannelLayout {
                path: id.into(),
                channel: super::super::rmd::OstChannel {
                    id: id.into(),
                    ..Default::default()
                },
                blob_dir: blob.into(),
                frames: vec![0],
                slices: vec![Default::default()],
                size_z: 1,
                extensions: vec![],
            },
            size_x: 1,
            size_y: 1,
            pixel_type,
            resolution: [None; 3],
        };
        assert_eq!(
            derived_reason(&image("DIC", "blob-chDIC", PixelType::Uint8)),
            None
        );
        assert_eq!(
            derived_reason(&image("GFPC", "blob-chGFPC", PixelType::Uint8)),
            None
        );
        assert!(derived_reason(&image("GFPmax", "blob-chGFPmax", PixelType::Uint8)).is_some());
        assert!(derived_reason(&image("GFPmax", "blob-chGFPmax", PixelType::Float32)).is_some());
        assert!(derived_reason(&image("XYZ", "blob-chXYZ0", PixelType::Uint8)).is_some());
        assert!(derived_reason(&image("indY", "blob-chindY0", PixelType::Uint8)).is_some());
    }

    #[test]
    fn time_step_is_the_median_frame_step() {
        assert_eq!(
            median_step(&[10000, 10040, 10080, 10200, 10240]),
            Some(40.0)
        );
        assert_eq!(median_step(&[10000]), None);
    }
}
