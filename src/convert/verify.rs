//! `--verify`: every chunk is decoded again through a fresh zarrs array
//! handle right after it is written and compared with the source samples.
//! Digests of both, in chunk order, go to the `conversion.json` receipt.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bioformats_rs::PixelType;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zarrs::array::{Array as ZarrArray, ArraySubset};
use zarrs::filesystem::FilesystemStore;

/// `bytes` as little-endian samples.
pub fn to_le(bytes: &[u8], pixel_type: PixelType, little_endian: bool) -> Cow<'_, [u8]> {
    let width = pixel_type.bytes_per_sample();
    if little_endian || width == 1 {
        return Cow::Borrowed(bytes);
    }
    let mut out = bytes.to_vec();
    for sample in out.chunks_exact_mut(width) {
        sample.reverse();
    }
    Cow::Owned(out)
}

/// Decode `origin`+`shape` of the array at `array_dir` (any Zarr version)
/// through a new store handle, as little-endian samples.
pub fn read_region_le(
    array_dir: &Path,
    origin: &[u64],
    shape: &[u64],
    pixel_type: PixelType,
) -> anyhow::Result<Vec<u8>> {
    let store = Arc::new(FilesystemStore::new(array_dir)?);
    let array = ZarrArray::open(store, "/")?;
    let subset = ArraySubset::new_with_start_shape(origin.to_vec(), shape.to_vec())?;
    macro_rules! read {
        ($ty:ty) => {{
            let values = array.retrieve_array_subset::<Vec<$ty>>(&subset)?;
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        }};
    }
    Ok(match pixel_type {
        PixelType::Bit | PixelType::Uint8 => array.retrieve_array_subset::<Vec<u8>>(&subset)?,
        PixelType::Int8 => read!(i8),
        PixelType::Uint16 => read!(u16),
        PixelType::Int16 => read!(i16),
        PixelType::Uint32 => read!(u32),
        PixelType::Int32 => read!(i32),
        PixelType::Float32 => read!(f32),
        PixelType::Float64 => read!(f64),
    })
}

/// A written chunk's source and decoded samples, little-endian.
pub struct CheckedChunk {
    pub source: Vec<u8>,
    pub output: Vec<u8>,
}

/// Decode the region just written and fail unless it equals `source`.
pub fn check_region(
    array_dir: &Path,
    origin: &[u64],
    shape: &[u64],
    pixel_type: PixelType,
    little_endian: bool,
    source: &[u8],
) -> anyhow::Result<CheckedChunk> {
    let source = to_le(source, pixel_type, little_endian).into_owned();
    let output = read_region_le(array_dir, origin, shape, pixel_type)?;
    if output != source {
        let first = output
            .iter()
            .zip(&source)
            .position(|(a, b)| a != b)
            .unwrap_or(output.len().min(source.len()));
        anyhow::bail!(
            "verification failed: {} at {origin:?}+{shape:?} decodes to {} bytes that differ \
             from the {} source bytes (first difference at byte {first})",
            array_dir.display(),
            output.len(),
            source.len()
        );
    }
    Ok(CheckedChunk { source, output })
}

/// Running digests of one (image, level, time, channel) stream, in chunk
/// order.
#[derive(Default)]
pub struct StreamDigest {
    source: Sha256,
    output: Sha256,
    voxels: u64,
    bytes: u64,
}

impl StreamDigest {
    pub fn update(&mut self, chunk: &CheckedChunk, bytes_per_sample: usize) {
        self.source.update(&chunk.source);
        self.output.update(&chunk.output);
        self.voxels += (chunk.source.len() / bytes_per_sample.max(1)) as u64;
        self.bytes += chunk.source.len() as u64;
    }

    pub fn finish(self, image: &str, level: usize, time: usize, channel: usize) -> Record {
        Record {
            image: image.to_string(),
            level,
            time,
            channel,
            voxels_verified: self.voxels,
            bytes_verified: self.bytes,
            source_voxel_sha256_chunk_order: hex(&self.source.finalize()),
            output_voxel_sha256_chunk_order: hex(&self.output.finalize()),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct Record {
    /// The image group's path in the store (`""` for the root).
    pub image: String,
    pub level: usize,
    pub time: usize,
    pub channel: usize,
    pub voxels_verified: u64,
    pub bytes_verified: u64,
    pub source_voxel_sha256_chunk_order: String,
    pub output_voxel_sha256_chunk_order: String,
}

/// Collects verification records of one conversion.
#[derive(Default)]
pub struct Verifier {
    records: Mutex<Vec<Record>>,
    chunks: AtomicU64,
}

impl Verifier {
    pub fn push(&self, record: Record) {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(record);
    }

    pub fn chunk_checked(&self) {
        self.chunks.fetch_add(1, Ordering::Relaxed);
    }

    pub fn chunks(&self) -> u64 {
        self.chunks.load(Ordering::Relaxed)
    }

    /// The records, by image, level, time and channel.
    pub fn records(&self) -> Vec<Record> {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        records.sort_by(|a, b| {
            (&a.image, a.level, a.time, a.channel).cmp(&(&b.image, b.level, b.time, b.channel))
        });
        records
    }
}

/// Feeds checked chunks, which may complete out of order, to per-(t, c)
/// digests in their production order.
pub struct OrderedDigests {
    next: usize,
    pending: BTreeMap<usize, (usize, usize, CheckedChunk)>,
    streams: BTreeMap<(usize, usize), StreamDigest>,
    bytes_per_sample: usize,
}

impl OrderedDigests {
    pub fn new(bytes_per_sample: usize) -> Self {
        Self {
            next: 0,
            pending: BTreeMap::new(),
            streams: BTreeMap::new(),
            bytes_per_sample,
        }
    }

    /// Chunk number `sequence` (0, 1, ... in chunk order) of stream `(t, c)`.
    pub fn add(&mut self, sequence: usize, t: usize, c: usize, chunk: CheckedChunk) {
        self.pending.insert(sequence, (t, c, chunk));
        while let Some((t, c, chunk)) = self.pending.remove(&self.next) {
            self.streams
                .entry((t, c))
                .or_default()
                .update(&chunk, self.bytes_per_sample);
            self.next += 1;
        }
    }

    pub fn finish(self, verifier: &Verifier, image: &str, level: usize) -> anyhow::Result<()> {
        if !self.pending.is_empty() {
            anyhow::bail!("verification is missing chunk {}", self.next);
        }
        for ((t, c), stream) in self.streams {
            verifier.push(stream.finish(image, level, t, c));
        }
        Ok(())
    }
}

/// Size, modification time and inode: a source changed during conversion
/// fails the receipt.
pub fn source_identity(path: &Path) -> anyhow::Result<Value> {
    let meta = std::fs::metadata(path)?;
    let mtime_ns = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut identity = json!({
        "size_bytes": if meta.is_dir() { dir_size(path) } else { meta.len() },
        "mtime_ns": mtime_ns as u64,
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        identity["inode"] = json!(meta.ino());
    }
    Ok(identity)
}

fn dir_size(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| match entry.metadata() {
                    Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
                    Ok(meta) => meta.len(),
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0)
}

/// Each verified image's multiscale levels as written: path, shape, chunk
/// shape, data type and coordinate transformations.
fn written_levels(output: &Path, image: &str) -> Value {
    let image_dir = output.join(image);
    let read_json = |path: std::path::PathBuf| -> Option<Value> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    };
    let attrs = read_json(image_dir.join("zarr.json"))
        .and_then(|group| group.get("attributes").cloned())
        .and_then(|attrs| attrs.get("ome").cloned())
        .or_else(|| read_json(image_dir.join(".zattrs")));
    let datasets = attrs
        .as_ref()
        .and_then(|attrs| attrs["multiscales"][0]["datasets"].as_array().cloned())
        .unwrap_or_default();
    let levels = datasets
        .iter()
        .map(|dataset| {
            let path = dataset["path"].as_str().unwrap_or_default();
            let array_dir = image_dir.join(path);
            let (shape, chunks, dtype) = if let Some(v3) = read_json(array_dir.join("zarr.json")) {
                (
                    v3["shape"].clone(),
                    v3["chunk_grid"]["configuration"]["chunk_shape"].clone(),
                    v3["data_type"].clone(),
                )
            } else if let Some(v2) = read_json(array_dir.join(".zarray")) {
                (
                    v2["shape"].clone(),
                    v2["chunks"].clone(),
                    v2["dtype"].clone(),
                )
            } else {
                (Value::Null, Value::Null, Value::Null)
            };
            json!({
                "path": path,
                "shape": shape,
                "chunk_shape": chunks,
                "data_type": dtype,
                "coordinateTransformations": dataset["coordinateTransformations"],
            })
        })
        .collect::<Vec<_>>();
    json!({
        "image": image,
        "name": attrs.as_ref().map(|attrs| attrs["multiscales"][0]["name"].clone()),
        "channel_names": attrs.as_ref().and_then(|attrs| attrs["omero"]["channels"].as_array().map(|channels| {
            channels.iter().map(|channel| channel["label"].clone()).collect::<Vec<_>>()
        })),
        "levels": levels,
    })
}

pub struct ReceiptInput<'a> {
    pub source: &'a Path,
    pub source_identity: Value,
    pub output: &'a Path,
    pub reader: &'a str,
    pub format: String,
    pub elapsed_seconds: f64,
}

/// Write `conversion.json` into the store and check the source did not
/// change while it was read.
pub fn write_receipt(input: ReceiptInput<'_>, verifier: &Verifier) -> anyhow::Result<()> {
    let after = source_identity(input.source)?;
    if after != input.source_identity {
        anyhow::bail!(
            "source {} changed during conversion ({} -> {after})",
            input.source.display(),
            input.source_identity
        );
    }
    let records = verifier.records();
    let mut images: Vec<&str> = records.iter().map(|record| record.image.as_str()).collect();
    images.dedup();
    let receipt = json!({
        "format_version": 1,
        "completed": true,
        "tool": env!("CARGO_PKG_NAME"),
        "tool_version": env!("CARGO_PKG_VERSION"),
        "source_path": input.source.display().to_string(),
        "source_identity": input.source_identity,
        "output_path": input.output.display().to_string(),
        "reader": input.reader,
        "format": input.format,
        "images": images.iter().map(|image| written_levels(input.output, image)).collect::<Vec<_>>(),
        "verified_bytes": records.iter().map(|record| record.bytes_verified).sum::<u64>(),
        "verified_chunks": verifier.chunks(),
        "verification": records,
        "verification_order": "image, level, time, channel; within each, chunks in z/y/x order, \
            valid region only; every chunk decoded again through a new zarrs handle right after \
            it was written and compared with the source samples (little-endian)",
        "elapsed_seconds": input.elapsed_seconds,
        "completed_unix_seconds": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
    });
    let path = input.output.join("conversion.json");
    let temp = input.output.join("conversion.json.tmp");
    std::fs::write(&temp, serde_json::to_string_pretty(&receipt)? + "\n")?;
    std::fs::rename(temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(bytes: &[u8]) -> CheckedChunk {
        CheckedChunk {
            source: bytes.to_vec(),
            output: bytes.to_vec(),
        }
    }

    #[test]
    fn out_of_order_chunks_are_digested_in_chunk_order() {
        let verifier = Verifier::default();
        let mut ordered = OrderedDigests::new(1);
        ordered.add(1, 0, 0, chunk(b"world"));
        ordered.add(2, 0, 1, chunk(b"other"));
        ordered.add(0, 0, 0, chunk(b"hello "));
        ordered.finish(&verifier, "", 0).unwrap();
        let records = verifier.records();
        let expected = hex(&Sha256::digest(b"hello world"));
        assert_eq!(records[0].source_voxel_sha256_chunk_order, expected);
        assert_eq!(records[0].output_voxel_sha256_chunk_order, expected);
        assert_eq!(records[0].voxels_verified, 11);
        assert_eq!(records[1].channel, 1);
    }

    #[test]
    fn a_missing_chunk_fails_the_level() {
        let mut ordered = OrderedDigests::new(1);
        ordered.add(1, 0, 0, chunk(b"x"));
        assert!(ordered.finish(&Verifier::default(), "", 0).is_err());
    }

    #[test]
    fn a_chunk_that_decodes_differently_fails() {
        use zarrs::array::ArrayBuilder;
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(FilesystemStore::new(temp.path()).unwrap());
        let array = ArrayBuilder::new(
            vec![1, 1, 1, 2, 2],
            vec![1, 1, 1, 2, 2],
            crate::convert::dtype::zarr_data_type(PixelType::Uint16),
            0u16,
        )
        .build(store, "/")
        .unwrap();
        array.store_metadata().unwrap();
        array
            .store_chunk(&[0, 0, 0, 0, 0], &[1u16, 2, 3, 4][..])
            .unwrap();
        let written: Vec<u8> = [1u16, 2, 3, 4]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let origin = [0u64; 5];
        let shape = [1u64, 1, 1, 2, 2];
        let checked = check_region(
            temp.path(),
            &origin,
            &shape,
            PixelType::Uint16,
            true,
            &written,
        )
        .unwrap();
        assert_eq!(checked.output, written);
        let mut corrupt = written.clone();
        corrupt[5] ^= 1;
        let err = check_region(
            temp.path(),
            &origin,
            &shape,
            PixelType::Uint16,
            true,
            &corrupt,
        )
        .err()
        .expect("mismatch must fail");
        assert!(
            err.to_string().contains("first difference at byte 5"),
            "{err}"
        );
    }

    #[test]
    fn big_endian_samples_are_digested_little_endian() {
        assert_eq!(
            to_le(&[0x12, 0x34, 0xab, 0xcd], PixelType::Uint16, false).as_ref(),
            &[0x34, 0x12, 0xcd, 0xab]
        );
    }
}
