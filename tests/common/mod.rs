//! Shared test helpers.
#![allow(dead_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use sha2::{Digest, Sha256};
use zarrs::array::{Array as ZarrArray, ArraySubset};
use zarrs::filesystem::FilesystemStore;

pub fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .unwrap()
}

/// A Zarr v3 array's samples in `origin`+`shape`, little-endian bytes.
pub fn read_le(array_dir: &Path, origin: &[u64], shape: &[u64]) -> Vec<u8> {
    let data_type = read_json(&array_dir.join("zarr.json"))["data_type"]
        .as_str()
        .unwrap()
        .to_string();
    let store = Arc::new(FilesystemStore::new(array_dir).unwrap());
    let array = ZarrArray::open(store, "/").unwrap();
    let subset = ArraySubset::new_with_start_shape(origin.to_vec(), shape.to_vec()).unwrap();
    match data_type.as_str() {
        "uint8" => array.retrieve_array_subset::<Vec<u8>>(&subset).unwrap(),
        "uint16" => array
            .retrieve_array_subset::<Vec<u16>>(&subset)
            .unwrap()
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect(),
        other => panic!("test helper does not read {other}"),
    }
}

/// sha256 of one (t, c) of a Zarr v3 array, its chunks' valid regions in
/// z/y/x chunk order: what `conversion.json` records.
pub fn chunk_order_digest(array_dir: &Path, t: u64, c: u64) -> String {
    let meta = read_json(&array_dir.join("zarr.json"));
    let shape: Vec<u64> = serde_json::from_value(meta["shape"].clone()).unwrap();
    let chunk: Vec<u64> =
        serde_json::from_value(meta["chunk_grid"]["configuration"]["chunk_shape"].clone()).unwrap();
    let mut hasher = Sha256::new();
    for z in (0..shape[2]).step_by(chunk[2] as usize) {
        for y in (0..shape[3]).step_by(chunk[3] as usize) {
            for x in (0..shape[4]).step_by(chunk[4] as usize) {
                let size = [
                    1,
                    1,
                    chunk[2].min(shape[2] - z),
                    chunk[3].min(shape[3] - y),
                    chunk[4].min(shape[4] - x),
                ];
                hasher.update(read_le(array_dir, &[t, c, z, y, x], &size));
            }
        }
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Check every `conversion.json` record against digests recomputed from the
/// store; returns the receipt.
pub fn assert_receipt_matches_store(output: &Path) -> Value {
    let receipt = read_json(&output.join("conversion.json"));
    assert_eq!(receipt["completed"], true);
    assert!(receipt["source_identity"]["size_bytes"].as_u64().is_some());
    assert!(receipt["source_identity"]["mtime_ns"].as_u64().is_some());
    assert!(receipt["elapsed_seconds"].as_f64().unwrap() >= 0.0);
    assert_eq!(receipt["tool_version"], env!("CARGO_PKG_VERSION"));
    let records = receipt["verification"].as_array().unwrap();
    assert!(!records.is_empty());
    for record in records {
        let array_dir = output
            .join(record["image"].as_str().unwrap())
            .join(record["level"].as_u64().unwrap().to_string());
        let expected = chunk_order_digest(
            &array_dir,
            record["time"].as_u64().unwrap(),
            record["channel"].as_u64().unwrap(),
        );
        assert_eq!(
            record["source_voxel_sha256_chunk_order"], expected,
            "{record}"
        );
        assert_eq!(
            record["output_voxel_sha256_chunk_order"], expected,
            "{record}"
        );
        assert!(record["voxels_verified"].as_u64().unwrap() > 0);
    }
    receipt
}
