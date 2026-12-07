use std::path::Path;

use bioformats_rs::{DimensionOrder, ImageMetadata, ImageReader, ImageReaderOptions};

pub use crate::convert::config::ReaderChoice;
use crate::convert::ims::{is_ims_path, ImsSource};

/// The converter's input: Bio-Formats, or a native reader for formats whose
/// stored pyramid and chunks Bio-Formats does not expose (Imaris HDF5).
pub struct BioformatsImageSource {
    backend: Backend,
}

enum Backend {
    Bioformats(Box<ImageReader>),
    Ims(Box<ImsSource>),
}

/// A source level's physical bounding box, `(z, y, x)` edges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhysicalExtent {
    pub min_zyx: [f64; 3],
    pub max_zyx: [f64; 3],
}

impl BioformatsImageSource {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        Self::open_with(path, ReaderChoice::Auto)
    }

    pub fn open_with(path: &Path, choice: ReaderChoice) -> anyhow::Result<Self> {
        if choice == ReaderChoice::Auto && is_ims_path(path) {
            match ImsSource::open(path) {
                Ok(ims) => {
                    return Ok(Self {
                        backend: Backend::Ims(Box::new(ims)),
                    })
                }
                Err(err) => tracing::warn!(
                    "native Imaris reader cannot open {}: {err:#}; using Bio-Formats",
                    path.display()
                ),
            }
        }
        let reader = ImageReader::open_with_options(
            path,
            ImageReaderOptions::new().flattened_resolutions(false),
        )?;
        Ok(Self {
            backend: Backend::Bioformats(Box::new(reader)),
        })
    }

    /// `bioformats` or `imaris-hdf5`.
    pub fn reader_name(&self) -> &'static str {
        match &self.backend {
            Backend::Bioformats(_) => "bioformats",
            Backend::Ims(_) => "imaris-hdf5",
        }
    }

    pub fn series_count(&self) -> usize {
        match &self.backend {
            Backend::Bioformats(reader) => reader.series_count(),
            Backend::Ims(_) => 1,
        }
    }

    pub fn set_series(&mut self, series: usize) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Bioformats(reader) => reader.set_series(series)?,
            Backend::Ims(_) if series == 0 => {}
            Backend::Ims(_) => anyhow::bail!("series {series} is out of range for 1 series"),
        }
        Ok(())
    }

    pub fn set_resolution(&mut self, level: usize) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Bioformats(reader) => reader.set_resolution(level)?,
            Backend::Ims(ims) => ims.set_resolution(level)?,
        }
        Ok(())
    }

    pub fn resolution_count(&self) -> usize {
        match &self.backend {
            Backend::Bioformats(reader) => reader.resolution_count(),
            Backend::Ims(ims) => ims.resolution_count(),
        }
    }

    pub fn metadata(&self) -> ImageMetadata {
        match &self.backend {
            Backend::Bioformats(reader) => reader.metadata().clone(),
            Backend::Ims(ims) => ims.metadata(),
        }
    }

    pub fn ome_metadata(&self) -> Option<bioformats_rs::OmeMetadata> {
        match &self.backend {
            Backend::Bioformats(reader) => reader.ome_metadata(),
            Backend::Ims(ims) => Some(ims.ome_metadata()),
        }
    }

    /// The stored chunk shape `(z, y, x)` of the current level, when the
    /// reader knows it.
    pub fn native_chunk_zyx(&self) -> Option<[usize; 3]> {
        match &self.backend {
            Backend::Bioformats(_) => None,
            Backend::Ims(ims) => ims.levels()[ims.current_resolution()].chunk_zyx,
        }
    }

    /// The physical bounding box of the current series, when the source
    /// records one; every stored level spans it.
    pub fn physical_extent(&self) -> Option<PhysicalExtent> {
        match &self.backend {
            Backend::Bioformats(_) => None,
            Backend::Ims(ims) => {
                let (min_zyx, max_zyx) = ims.extent_zyx();
                Some(PhysicalExtent { min_zyx, max_zyx })
            }
        }
    }

    /// Per-channel display windows the source records.
    pub fn channel_display_windows(&self) -> Option<Vec<Option<(f64, f64)>>> {
        match &self.backend {
            Backend::Bioformats(_) => None,
            Backend::Ims(ims) => Some(ims.channels().iter().map(|c| c.color_range).collect()),
        }
    }

    /// Source attributes to keep in the image group, as `(key, value)`.
    pub fn source_attributes(&self) -> Option<(&'static str, serde_json::Value)> {
        match &self.backend {
            Backend::Bioformats(_) => None,
            Backend::Ims(ims) => Some(("imaris_source", ims.source_attributes())),
        }
    }

    pub fn open_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> anyhow::Result<Vec<u8>> {
        match &mut self.backend {
            Backend::Bioformats(reader) => Ok(reader.open_bytes_region(plane_index, x, y, w, h)?),
            Backend::Ims(ims) => ims.open_region(plane_index, x, y, w, h),
        }
    }

    /// A `(z, y, x)` block of the current level, z-major, in the metadata's
    /// byte order, when the reader can read one in a single call. `None`
    /// means: read it plane by plane.
    pub fn read_block(
        &mut self,
        t: usize,
        c: usize,
        origin: [usize; 3],
        shape: [usize; 3],
    ) -> Option<anyhow::Result<Vec<u8>>> {
        match &mut self.backend {
            Backend::Bioformats(_) => None,
            Backend::Ims(ims) => Some(ims.read_block(t, c, origin, shape)),
        }
    }
}

pub fn plane_index(
    order: DimensionOrder,
    z: u32,
    c: u32,
    t: u32,
    sz: u32,
    sc: u32,
    st: u32,
) -> u32 {
    match order {
        DimensionOrder::XYZCT => t * sz * sc + c * sz + z,
        DimensionOrder::XYZTC => c * sz * st + t * sz + z,
        DimensionOrder::XYCZT => t * sc * sz + z * sc + c,
        DimensionOrder::XYCTZ => z * sc * st + t * sc + c,
        DimensionOrder::XYTCZ => z * st * sc + c * st + t,
        DimensionOrder::XYTZC => c * st * sz + z * st + t,
    }
}
