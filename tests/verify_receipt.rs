#![cfg(feature = "core-bioformats")]
//! `--verify` on Bio-Formats inputs: every chunk is checked and the
//! `conversion.json` digests are those of the store in chunk order.

mod common;

use std::fs;
use std::path::Path;

use img2omezarr::convert::config::{
    CompressionCodec, CompressionSettings, ConversionSettings, ConvertJob, NgffVersion,
    OutputTarget, ResolutionPolicy,
};
use img2omezarr::convert::convert_many;
use img2omezarr::convert::progress::NoProgress;

fn settings(workers: usize) -> ConversionSettings {
    let mut settings = ConversionSettings::default();
    settings.tile_width = 4;
    settings.tile_height = 3;
    settings.chunk_depth = 2;
    settings.resolution_policy = ResolutionPolicy::ExplicitLevels(2);
    settings.compression = CompressionSettings {
        codec: CompressionCodec::Zstd,
        level: Some(1),
    };
    settings.max_workers = workers;
    settings.overwrite = true;
    settings.verify = true;
    settings
}

fn convert(input: &Path, output: &Path, settings: ConversionSettings) {
    convert_many(
        vec![ConvertJob {
            input: input.to_path_buf(),
            output: OutputTarget::Local(output.to_path_buf()),
        }],
        settings,
        NoProgress,
    )
    .expect("verified conversion");
}

#[test]
fn verified_fake_input_has_a_receipt_matching_the_store_for_any_worker_count() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp
        .path()
        .join("verify&sizeX=9&sizeY=7&sizeZ=5&sizeC=2&sizeT=2&pixelType=uint16.fake");
    fs::write(&input, b"").unwrap();
    let mut receipts = Vec::new();
    for workers in [1, 4] {
        let output = temp.path().join(format!("w{workers}.ome.zarr"));
        convert(&input, &output, settings(workers));
        let receipt = common::assert_receipt_matches_store(&output);
        assert_eq!(receipt["reader"], "bioformats");
        // 2 levels x 2 timepoints x 2 channels, level 0 and the generated level
        let records = receipt["verification"].as_array().unwrap();
        assert_eq!(records.len(), 8);
        assert_eq!(records[0]["voxels_verified"], 9 * 7 * 5);
        let chunks: u64 = (0..2)
            .map(|level| {
                let meta = common::read_json(&output.join(format!("{level}/zarr.json")));
                let shape = meta["shape"].as_array().unwrap();
                let chunk = meta["chunk_grid"]["configuration"]["chunk_shape"]
                    .as_array()
                    .unwrap();
                shape
                    .iter()
                    .zip(chunk)
                    .map(|(n, c)| n.as_u64().unwrap().div_ceil(c.as_u64().unwrap()))
                    .product::<u64>()
            })
            .sum();
        assert_eq!(receipt["verified_chunks"], chunks, "every chunk checked");
        receipts.push(receipt["verification"].clone());
    }
    assert_eq!(receipts[0], receipts[1], "digests do not depend on workers");
}

#[test]
fn verified_ngff_04_output_checks_every_chunk() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp
        .path()
        .join("v04&sizeX=6&sizeY=5&sizeZ=3&sizeC=1&pixelType=uint8.fake");
    fs::write(&input, b"").unwrap();
    let output = temp.path().join("v04.ome.zarr");
    let mut settings = settings(2);
    settings.ngff_version = NgffVersion::V04;
    settings.compression = CompressionSettings {
        codec: CompressionCodec::Blosc,
        level: Some(5),
    };
    convert(&input, &output, settings);
    let receipt = common::read_json(&output.join("conversion.json"));
    assert_eq!(receipt["verification"].as_array().unwrap().len(), 2);
    assert_eq!(receipt["verification"][0]["voxels_verified"], 6 * 5 * 3);
    assert_eq!(
        receipt["verification"][0]["source_voxel_sha256_chunk_order"],
        receipt["verification"][0]["output_voxel_sha256_chunk_order"]
    );
}

#[test]
fn without_verify_no_receipt_is_written() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("plain&sizeX=4&sizeY=4.fake");
    fs::write(&input, b"").unwrap();
    let output = temp.path().join("plain.ome.zarr");
    let mut settings = settings(1);
    settings.verify = false;
    convert(&input, &output, settings);
    assert!(!output.join("conversion.json").exists());
}
