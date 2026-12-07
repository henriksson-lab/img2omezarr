//! Native Imaris 5.5 (`.ims`, HDF5) volume source.
//!
//! Written from the public Imaris file format description
//! (<https://imaris.oxinst.com/support/imaris-file-format>) on top of the
//! BSD-licensed `hdf5-pure-rust` crate. It exists because the converter needs
//! three things the Bio-Formats model of these files does not give it:
//!
//! - the valid image size per level (`ImageSizeX/Y/Z` on each channel group),
//!   not the chunk-padded `Data` dataset shape;
//! - every `ResolutionLevel` as one pyramid, also when Imaris halved Z;
//! - reads of whole native HDF5 chunks. Plane-by-plane region reads decompress
//!   each `64 x 128 x 128` chunk once per plane, 64 times over.
//!
//! The physical extent (`ExtMin*`/`ExtMax*`) gives each level's scale
//! (`extent / size`) and first voxel centre (`ExtMin + scale / 2`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bioformats_rs::{
    DimensionOrder, ImageMetadata, MetadataValue, OmeChannel, OmeImage, OmeMetadata, PixelType,
};
use hdf5_pure_rust::{Attribute, Dataset, File, Group, HyperslabDim, Selection};
use serde_json::{json, Map, Value};

/// One `DataSet/ResolutionLevel N`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImsLevel {
    /// Valid voxels, `(z, y, x)`, from the `ImageSize*` attributes.
    pub shape_zyx: [usize; 3],
    /// The stored `Data` shape, padded up to whole chunks.
    pub stored_zyx: [usize; 3],
    pub chunk_zyx: Option<[usize; 3]>,
    /// Whether every channel's stored `Data` is whole chunks, as Imaris
    /// writes it. hdf5-pure-rust 0.3.10 lays out a partial edge chunk with
    /// the clipped extent's strides in hyperslab reads (its full-dataset read
    /// is right), so blocks of other datasets are cut from a whole read.
    pub whole_chunks: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ImsChannel {
    pub name: Option<String>,
    /// `Color`, as 0..1 RGB.
    pub color: Option<[f64; 3]>,
    /// `ColorRange`: the display window.
    pub color_range: Option<(f64, f64)>,
    pub opacity: Option<f64>,
}

pub struct ImsSource {
    path: PathBuf,
    file: File,
    levels: Vec<ImsLevel>,
    size_t: usize,
    size_c: usize,
    pixel_type: PixelType,
    /// `ExtMin`/`ExtMax`, `(z, y, x)`, in micrometres when `calibrated`.
    extent_min_zyx: [f64; 3],
    extent_max_zyx: [f64; 3],
    calibrated: bool,
    channels: Vec<ImsChannel>,
    datasets: HashMap<(usize, usize, usize), Dataset>,
    current_level: usize,
    /// One whole `(level, t, c)` dataset, little-endian, for levels whose
    /// stored shape is not whole chunks (see [`ImsLevel::whole_chunks`]).
    whole: Option<((usize, usize, usize), Vec<u8>)>,
}

pub fn is_ims_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ims"))
}

fn hdf5<T>(result: hdf5_pure_rust::Result<T>, what: &str) -> anyhow::Result<T> {
    result.map_err(|err| anyhow::anyhow!("Imaris {what}: {err}"))
}

/// The numbered children `PREFIX0`, `PREFIX1`, ... of `group`, which must be
/// contiguous from zero.
fn numbered_members(group: &Group, prefix: &str) -> anyhow::Result<usize> {
    let mut indices = hdf5(group.member_names(), "member list")?
        .into_iter()
        .filter_map(|name| name.strip_prefix(prefix)?.parse::<usize>().ok())
        .collect::<Vec<_>>();
    indices.sort_unstable();
    if indices.iter().enumerate().any(|(i, index)| i != *index) {
        anyhow::bail!("Imaris `{prefix}N` members are not numbered 0..n: {indices:?}");
    }
    Ok(indices.len())
}

/// An attribute as text: Imaris writes strings as arrays of single characters.
fn attr_text(attr: &Attribute) -> Option<String> {
    let dtype = attr.dtype();
    if dtype.is_string() {
        let joined = attr.read_strings().ok()?.concat();
        return Some(joined.trim_end_matches('\0').to_string());
    }
    if dtype.is_integer() {
        return attr.read_scalar_i64().map(|value| value.to_string());
    }
    if dtype.is_float() {
        return attr.read_scalar_f64().map(|value| value.to_string());
    }
    None
}

fn group_text(group: &Group, name: &str) -> Option<String> {
    attr_text(&group.attr(name).ok()?)
}

fn group_f64(group: &Group, name: &str) -> Option<f64> {
    group_text(group, name)?.trim().parse::<f64>().ok()
}

/// An attribute as JSON: text, or a scalar or list of numbers (as h5py gives
/// them: a 0-d attribute is a scalar, any other shape a list).
fn attr_json(attr: &Attribute) -> Value {
    let dtype = attr.dtype();
    let scalar = attr.shape().is_empty();
    let values = if dtype.is_string() {
        return attr_text(attr).map_or(Value::Null, Value::String);
    } else if dtype.is_integer() {
        if dtype.is_signed().unwrap_or(true) {
            attr.read::<i64>()
                .map(|values| values.into_iter().map(Value::from).collect::<Vec<_>>())
        } else {
            attr.read::<u64>()
                .map(|values| values.into_iter().map(Value::from).collect::<Vec<_>>())
        }
    } else if dtype.is_float() {
        attr.read::<f64>()
            .map(|values| values.into_iter().map(Value::from).collect::<Vec<_>>())
    } else {
        return Value::Null;
    };
    match values {
        Ok(mut values) if scalar && values.len() == 1 => values.remove(0),
        Ok(values) => Value::Array(values),
        Err(_) => Value::Null,
    }
}

fn attrs_json(attrs: hdf5_pure_rust::Result<Vec<Attribute>>) -> Value {
    let mut map = Map::new();
    for attr in attrs.unwrap_or_default() {
        map.insert(attr.name().to_string(), attr_json(&attr));
    }
    Value::Object(map)
}

/// `group`'s attributes and, keyed by relative path, every subgroup's.
fn collect_group_attrs(group: &Group, prefix: &str, out: &mut Map<String, Value>) {
    let mut names = group.member_names().unwrap_or_default();
    names.sort();
    for name in names {
        let Ok(child) = group.group(&name) else {
            continue;
        };
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        out.insert(path.clone(), attrs_json(child.attrs()));
        collect_group_attrs(&child, &path, out);
    }
}

fn pixel_type_of(dataset: &Dataset) -> anyhow::Result<PixelType> {
    let dtype = hdf5(dataset.dtype(), "data type")?;
    let size = dtype.size();
    let signed = dtype.is_signed().unwrap_or(false);
    Ok(match (dtype.is_float(), size, signed) {
        (true, 4, _) => PixelType::Float32,
        (true, 8, _) => PixelType::Float64,
        (false, 1, false) => PixelType::Uint8,
        (false, 1, true) => PixelType::Int8,
        (false, 2, false) => PixelType::Uint16,
        (false, 2, true) => PixelType::Int16,
        (false, 4, false) => PixelType::Uint32,
        (false, 4, true) => PixelType::Int32,
        _ => anyhow::bail!("Imaris data type of {size} bytes is not supported"),
    })
}

/// `selection` of `dataset` (`Err(())`: all of it) as little-endian bytes.
fn read_le(
    pixel_type: PixelType,
    selection: impl FnOnce() -> Result<Selection, ()>,
    dataset: &Dataset,
) -> anyhow::Result<Vec<u8>> {
    let selection = selection();
    macro_rules! read {
        ($ty:ty) => {{
            let values: Vec<$ty> = match selection {
                Ok(selection) => hdf5(dataset.read_slice::<$ty, _>(selection), "read")?,
                Err(()) => hdf5(dataset.read::<$ty>(), "read")?,
            };
            if std::mem::size_of::<$ty>() == 1 || cfg!(target_endian = "little") {
                bytemuck::cast_slice::<$ty, u8>(&values).to_vec()
            } else {
                values
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect()
            }
        }};
    }
    Ok(match pixel_type {
        PixelType::Bit | PixelType::Uint8 => match selection {
            Ok(selection) => hdf5(dataset.read_slice::<u8, _>(selection), "read")?,
            Err(()) => hdf5(dataset.read::<u8>(), "read")?,
        },
        PixelType::Int8 => read!(i8),
        PixelType::Uint16 => read!(u16),
        PixelType::Int16 => read!(i16),
        PixelType::Uint32 => read!(u32),
        PixelType::Int32 => read!(i32),
        PixelType::Float32 => read!(f32),
        PixelType::Float64 => read!(f64),
    })
}

fn level_path(level: usize, t: usize, c: usize) -> String {
    format!("/DataSet/ResolutionLevel {level}/TimePoint {t}/Channel {c}")
}

impl ImsSource {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let file = hdf5(File::open(path), "open")?;
        let data_set = hdf5(file.group("/DataSet"), "/DataSet")?;
        let level_count = numbered_members(&data_set, "ResolutionLevel ")?;
        if level_count == 0 {
            anyhow::bail!("Imaris file has no ResolutionLevel");
        }
        let level0 = hdf5(data_set.group("ResolutionLevel 0"), "ResolutionLevel 0")?;
        let size_t = numbered_members(&level0, "TimePoint ")?;
        let time0 = hdf5(level0.group("TimePoint 0"), "TimePoint 0")?;
        let size_c = numbered_members(&time0, "Channel ")?;
        if size_t == 0 || size_c == 0 {
            anyhow::bail!("Imaris file has no timepoints or channels");
        }

        let mut levels = Vec::with_capacity(level_count);
        let mut pixel_type = None;
        for level in 0..level_count {
            let mut layout: Option<ImsLevel> = None;
            for t in 0..size_t {
                for c in 0..size_c {
                    let group_path = level_path(level, t, c);
                    let group = hdf5(file.group(&group_path), &group_path)?;
                    let size = |axis: &str| -> anyhow::Result<usize> {
                        group_text(&group, &format!("ImageSize{axis}"))
                            .and_then(|text| text.trim().parse::<usize>().ok())
                            .ok_or_else(|| {
                                anyhow::anyhow!("Imaris {group_path} has no ImageSize{axis}")
                            })
                    };
                    let shape_zyx = [size("Z")?, size("Y")?, size("X")?];
                    let data = hdf5(group.dataset("Data"), &format!("{group_path}/Data"))?;
                    let stored = hdf5(data.shape(), "Data shape")?;
                    let [sz, sy, sx] = <[u64; 3]>::try_from(stored.as_slice())
                        .map_err(|_| anyhow::anyhow!("Imaris {group_path}/Data is not 3-D"))?;
                    let stored_zyx = [sz as usize, sy as usize, sx as usize];
                    if shape_zyx
                        .iter()
                        .zip(stored_zyx)
                        .any(|(&size, stored)| size == 0 || size > stored)
                    {
                        anyhow::bail!(
                            "Imaris {group_path}: ImageSize {shape_zyx:?} does not fit Data {stored_zyx:?}"
                        );
                    }
                    // Some HDF5 layout versions append the element size as
                    // an extra chunk dimension.
                    let raw_chunk = hdf5(data.chunk(), "chunk layout")?;
                    let chunk_zyx = raw_chunk
                        .as_ref()
                        .and_then(|chunk| <[u64; 3]>::try_from(chunk.get(..3)?).ok())
                        .map(|chunk| chunk.map(|value| value as usize));
                    let whole_chunks = match (&raw_chunk, chunk_zyx) {
                        (None, _) => true,
                        (Some(_), Some(chunk)) => (0..3).all(|axis| {
                            chunk[axis] > 0 && stored_zyx[axis].is_multiple_of(chunk[axis])
                        }),
                        (Some(_), None) => false,
                    };
                    let this_type = pixel_type_of(&data)?;
                    if *pixel_type.get_or_insert(this_type) != this_type {
                        anyhow::bail!("Imaris channels have different data types");
                    }
                    let this = ImsLevel {
                        shape_zyx,
                        stored_zyx,
                        chunk_zyx,
                        whole_chunks,
                    };
                    match &mut layout {
                        Some(first) if !this.whole_chunks => first.whole_chunks = false,
                        _ => {}
                    }
                    match &layout {
                        None => layout = Some(this),
                        Some(first) if first.shape_zyx != this.shape_zyx => {
                            anyhow::bail!("Imaris ResolutionLevel {level}: channels differ in size")
                        }
                        // a channel with other chunks: no one native chunk shape
                        Some(first) if first.chunk_zyx != this.chunk_zyx => {
                            layout = Some(ImsLevel {
                                chunk_zyx: None,
                                ..first.clone()
                            })
                        }
                        Some(_) => {}
                    }
                }
            }
            levels.push(layout.expect("at least one channel"));
        }

        let image = hdf5(file.group("/DataSetInfo/Image"), "/DataSetInfo/Image")?;
        let unit = group_text(&image, "Unit").unwrap_or_default();
        let calibrated = matches!(unit.trim(), "um" | "µm" | "micron" | "micrometer");
        let extent = |name: &str| group_f64(&image, name);
        let base = levels[0].shape_zyx;
        let (extent_min_zyx, extent_max_zyx) = match (
            [extent("ExtMin2"), extent("ExtMin1"), extent("ExtMin0")],
            [extent("ExtMax2"), extent("ExtMax1"), extent("ExtMax0")],
        ) {
            ([Some(z0), Some(y0), Some(x0)], [Some(z1), Some(y1), Some(x1)])
                if [z0, y0, x0, z1, y1, x1].iter().all(|v| v.is_finite())
                    && z1 > z0
                    && y1 > y0
                    && x1 > x0 =>
            {
                ([z0, y0, x0], [z1, y1, x1])
            }
            // No usable extent: one unit per level-zero voxel.
            _ => ([0.0; 3], base.map(|size| size as f64)),
        };

        let mut channels = Vec::with_capacity(size_c);
        for c in 0..size_c {
            let Ok(group) = file.group(&format!("/DataSetInfo/Channel {c}")) else {
                channels.push(ImsChannel::default());
                continue;
            };
            let numbers = |name: &str| -> Option<Vec<f64>> {
                group_text(&group, name)?
                    .split_whitespace()
                    .map(|value| value.parse::<f64>().ok())
                    .collect()
            };
            channels.push(ImsChannel {
                name: group_text(&group, "Name").filter(|name| !name.trim().is_empty()),
                color: numbers("Color").and_then(|rgb| <[f64; 3]>::try_from(rgb).ok()),
                color_range: numbers("ColorRange")
                    .and_then(|range| <[f64; 2]>::try_from(range).ok())
                    .filter(|[start, end]| start < end)
                    .map(|[start, end]| (start, end)),
                opacity: group_f64(&group, "ColorOpacity"),
            });
        }

        Ok(Self {
            path: path.to_path_buf(),
            file,
            levels,
            size_t,
            size_c,
            pixel_type: pixel_type.expect("at least one channel"),
            extent_min_zyx,
            extent_max_zyx,
            calibrated,
            channels,
            datasets: HashMap::new(),
            current_level: 0,
            whole: None,
        })
    }

    pub fn levels(&self) -> &[ImsLevel] {
        &self.levels
    }

    pub fn channels(&self) -> &[ImsChannel] {
        &self.channels
    }

    pub fn resolution_count(&self) -> usize {
        self.levels.len()
    }

    pub fn set_resolution(&mut self, level: usize) -> anyhow::Result<()> {
        if level >= self.levels.len() {
            anyhow::bail!("Imaris resolution {level} is out of range");
        }
        self.current_level = level;
        Ok(())
    }

    pub fn current_resolution(&self) -> usize {
        self.current_level
    }

    /// The physical bounding box, `(min, max)` as `(z, y, x)`.
    pub fn extent_zyx(&self) -> ([f64; 3], [f64; 3]) {
        (self.extent_min_zyx, self.extent_max_zyx)
    }

    pub fn calibrated(&self) -> bool {
        self.calibrated
    }

    pub fn name(&self) -> String {
        let name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("image");
        name.strip_suffix(".ims")
            .or_else(|| name.strip_suffix(".IMS"))
            .unwrap_or(name)
            .to_string()
    }

    /// The current level as Bio-Formats metadata: XYZCT planes.
    pub fn metadata(&self) -> ImageMetadata {
        let level = &self.levels[self.current_level];
        let [size_z, size_y, size_x] = level.shape_zyx.map(|size| size as u32);
        let mut series_metadata = HashMap::new();
        series_metadata.insert("ImageName".to_string(), MetadataValue::String(self.name()));
        series_metadata.insert(
            "reader".to_string(),
            MetadataValue::String("img2omezarr Imaris HDF5".to_string()),
        );
        ImageMetadata {
            size_x,
            size_y,
            size_z,
            size_c: self.size_c as u32,
            size_t: self.size_t as u32,
            pixel_type: self.pixel_type,
            bits_per_pixel: (self.pixel_type.bytes_per_sample() * 8) as u16,
            image_count: size_z * (self.size_c * self.size_t) as u32,
            dimension_order: DimensionOrder::XYZCT,
            is_little_endian: true,
            resolution_count: self.levels.len() as u32,
            series_metadata,
            ..Default::default()
        }
    }

    pub fn ome_metadata(&self) -> OmeMetadata {
        let base = self.levels[0].shape_zyx;
        let pitch = |axis: usize| {
            (self.extent_max_zyx[axis] - self.extent_min_zyx[axis]) / base[axis] as f64
        };
        let unit = (!self.calibrated).then(|| "pixel".to_string());
        let channels = self
            .channels
            .iter()
            .map(|channel| OmeChannel {
                name: channel.name.clone(),
                samples_per_pixel: 1,
                color: channel.color.map(|[r, g, b]| {
                    let byte = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u32;
                    ((byte(r) << 24) | (byte(g) << 16) | (byte(b) << 8) | 0xFF) as i32
                }),
                ..Default::default()
            })
            .collect();
        OmeMetadata {
            images: vec![OmeImage {
                name: Some(self.name()),
                physical_size_x: Some(pitch(2)),
                physical_size_y: Some(pitch(1)),
                physical_size_z: Some(pitch(0)),
                physical_size_x_unit: unit.clone(),
                physical_size_y_unit: unit.clone(),
                physical_size_z_unit: unit,
                channels,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// The file's attributes as the original Python converter recorded them:
    /// the root group's, and every `DataSetInfo` group's by relative path.
    pub fn source_attributes(&self) -> Value {
        let mut info = Map::new();
        if let Ok(group) = self.file.group("/DataSetInfo") {
            info.insert("/".to_string(), attrs_json(group.attrs()));
            collect_group_attrs(&group, "", &mut info);
        }
        json!({
            "path": self.path.display().to_string(),
            "root_attributes": attrs_json(self.file.attrs()),
            "dataset_info_attributes": Value::Object(info),
        })
    }

    fn dataset(&mut self, t: usize, c: usize) -> anyhow::Result<&Dataset> {
        let key = (self.current_level, t, c);
        if !self.datasets.contains_key(&key) {
            let path = format!("{}/Data", level_path(key.0, t, c));
            let dataset = hdf5(self.file.dataset(&path), &path)?;
            self.datasets.insert(key, dataset);
        }
        Ok(&self.datasets[&key])
    }

    /// Plane `plane_index` (XYZCT) of the current level, the region
    /// `x, y, w, h`.
    pub fn open_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> anyhow::Result<Vec<u8>> {
        let size_z = self.levels[self.current_level].shape_zyx[0];
        let plane = plane_index as usize;
        let (z, c, t) = (
            plane % size_z,
            (plane / size_z) % self.size_c,
            plane / (size_z * self.size_c),
        );
        self.read_block(
            t,
            c,
            [z, y as usize, x as usize],
            [1, h as usize, w as usize],
        )
    }

    /// The `(z, y, x)` block at `origin` of size `shape` of the current level,
    /// little-endian, z-major. One hyperslab: each HDF5 chunk is decoded once.
    pub fn read_block(
        &mut self,
        t: usize,
        c: usize,
        origin: [usize; 3],
        shape: [usize; 3],
    ) -> anyhow::Result<Vec<u8>> {
        let valid = self.levels[self.current_level].shape_zyx;
        if t >= self.size_t
            || c >= self.size_c
            || (0..3).any(|axis| shape[axis] == 0 || origin[axis] + shape[axis] > valid[axis])
        {
            anyhow::bail!("Imaris block {origin:?}+{shape:?} (t {t}, c {c}) is out of range");
        }
        let pixel_type = self.pixel_type;
        let level = self.levels[self.current_level].clone();
        let bytes = if level.whole_chunks {
            let selection = Selection::Hyperslab(
                (0..3)
                    .map(|axis| HyperslabDim::new(origin[axis] as u64, 1, shape[axis] as u64, 1))
                    .collect(),
            );
            let dataset = self.dataset(t, c)?;
            read_le(pixel_type, || Ok(selection), dataset)?
        } else {
            let key = (self.current_level, t, c);
            if self.whole.as_ref().is_none_or(|(cached, _)| *cached != key) {
                self.whole = None;
                let dataset = self.dataset(t, c)?;
                let all = read_le(pixel_type, || Err(()), dataset)?;
                self.whole = Some((key, all));
            }
            let (_, all) = self.whole.as_ref().expect("just read");
            let bps = pixel_type.bytes_per_sample();
            let [_, stored_y, stored_x] = level.stored_zyx;
            let row = shape[2] * bps;
            let mut out = Vec::with_capacity(shape.iter().product::<usize>() * bps);
            for z in origin[0]..origin[0] + shape[0] {
                for y in origin[1]..origin[1] + shape[1] {
                    let at = ((z * stored_y + y) * stored_x + origin[2]) * bps;
                    out.extend_from_slice(&all[at..at + row]);
                }
            }
            out
        };
        let expected = shape.iter().product::<usize>() * pixel_type.bytes_per_sample();
        if bytes.len() != expected {
            anyhow::bail!(
                "Imaris read {} bytes for a block of {expected}",
                bytes.len()
            );
        }
        Ok(bytes)
    }
}
