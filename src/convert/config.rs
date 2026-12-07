use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct ConvertJob {
    pub input: PathBuf,
    pub output: OutputTarget,
}

#[derive(Debug, Clone)]
pub enum OutputTarget {
    Local(PathBuf),
    Upload(UploadTarget),
}

#[derive(Debug, Clone)]
pub enum UploadTarget {
    Local(PathBuf),
    #[cfg(feature = "upload-s3")]
    S3 {
        bucket: String,
        prefix: String,
        region: Option<String>,
        endpoint: Option<String>,
        credentials: Option<S3Credentials>,
    },
}

#[cfg(feature = "upload-s3")]
#[derive(Debug, Clone)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NgffVersion {
    V06,
    V05,
    V04,
}

impl Default for NgffVersion {
    fn default() -> Self {
        Self::V05
    }
}

impl NgffVersion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V06 => "0.6",
            Self::V05 => "0.5",
            Self::V04 => "0.4",
        }
    }
}

#[derive(Debug, Clone)]
pub enum SeriesSelection {
    All,
    Indices(Vec<usize>),
}

impl Default for SeriesSelection {
    fn default() -> Self {
        Self::All
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionPolicy {
    TargetMinSize(u32),
    ExplicitLevels(usize),
    ExistingOrTargetMinSize(u32),
}

impl Default for ResolutionPolicy {
    /// Reuse a source's stored pyramid; generate levels otherwise.
    fn default() -> Self {
        Self::ExistingOrTargetMinSize(256)
    }
}

/// Which reader opens an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReaderChoice {
    /// A native reader where there is one (Imaris `.ims`), else Bio-Formats.
    #[default]
    Auto,
    Bioformats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Downsampling {
    Nearest,
    Average,
}

impl Default for Downsampling {
    fn default() -> Self {
        Self::Average
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionCodec {
    Zstd,
    Blosc,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompressionSettings {
    pub codec: CompressionCodec,
    pub level: Option<i32>,
}

impl Default for CompressionSettings {
    fn default() -> Self {
        Self {
            codec: CompressionCodec::Zstd,
            level: Some(3),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConversionSettings {
    pub ngff_version: NgffVersion,
    pub series: SeriesSelection,
    pub tile_width: usize,
    pub tile_height: usize,
    pub chunk_depth: usize,
    pub resolution_policy: ResolutionPolicy,
    pub downsampling: Downsampling,
    pub compression: CompressionSettings,
    pub overwrite: bool,
    pub write_omero_metadata: bool,
    pub write_ome_xml: bool,
    /// Total CPU budget including stateful reader producers and chunk workers.
    /// Defaults to all available cores; 1 selects the serial path.
    pub max_workers: usize,
    /// Where each image's level-0 translation comes from
    /// (`docs/tile-positions.md`).
    pub positions: crate::convert::positions::PositionSettings,
    /// Chunk levels copied from the source (level 0 and stored pyramid
    /// levels) like the source stores them, when its chunks are known and of
    /// a sensible size. Generated levels use the tile/depth settings.
    pub source_chunks: bool,
    /// Decode every chunk again after writing it and compare it with the
    /// source; write a `conversion.json` receipt with digests.
    pub verify: bool,
    pub reader: ReaderChoice,
}

impl Default for ConversionSettings {
    fn default() -> Self {
        Self {
            ngff_version: NgffVersion::V05,
            series: SeriesSelection::All,
            tile_width: 64,
            tile_height: 64,
            chunk_depth: 32,
            resolution_policy: ResolutionPolicy::default(),
            downsampling: Downsampling::Average,
            compression: CompressionSettings::default(),
            overwrite: false,
            write_omero_metadata: true,
            write_ome_xml: true,
            max_workers: std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1),
            positions: Default::default(),
            source_chunks: true,
            verify: false,
            reader: ReaderChoice::Auto,
        }
    }
}
