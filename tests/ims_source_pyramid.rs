#![cfg(feature = "core-bioformats")]
//! The native Imaris reader on a small synthetic `.ims`: a 2-level pyramid
//! whose second level halves Z too, chunk-padded `Data`, `ImageSize*`
//! attributes, a physical extent and per-channel names/colours.

mod common;

use std::path::{Path, PathBuf};

use hdf5_pure_rust::WritableFile;
use img2omezarr::convert::config::{
    CompressionCodec, CompressionSettings, ConversionSettings, ConvertJob, OutputTarget,
    ResolutionPolicy,
};
use img2omezarr::convert::convert_many;
use img2omezarr::convert::progress::NoProgress;
use serde_json::{json, Value};

/// `(valid zyx, stored zyx, chunk zyx)` per level.
const LEVELS: [([usize; 3], [usize; 3], [usize; 3]); 2] = [
    ([20, 40, 50], [32, 48, 64], [16, 32, 32]),
    ([10, 20, 25], [16, 32, 32], [16, 32, 32]),
];
const EXT_MIN_XYZ: [f64; 3] = [100.0, 200.0, -5.0];
const EXT_MAX_XYZ: [f64; 3] = [200.0, 260.0, 75.0];
const PAD: u16 = 999;

fn value(level: usize, c: usize, z: usize, y: usize, x: usize) -> u16 {
    (1000 * level + 300 * c + 13 * z + 5 * y + x) as u16
}

/// Imaris writes text attributes as arrays of one-character strings.
macro_rules! text {
    ($group:expr, $name:expr, $value:expr) => {{
        let value: String = $value.to_string();
        let chars: Vec<String> = value.chars().map(String::from).collect();
        let chars: Vec<&str> = chars.iter().map(String::as_str).collect();
        $group.add_fixed_ascii_attr_array($name, &chars, 1).unwrap();
    }};
}

fn write_ims(path: &Path) {
    let mut file = WritableFile::create(path).unwrap();
    {
        let mut info = file.create_group("DataSetInfo").unwrap();
        {
            let mut image = info.create_group("Image").unwrap();
            text!(image, "Unit", "um");
            for axis in 0..3 {
                text!(image, &format!("ExtMin{axis}"), EXT_MIN_XYZ[axis]);
                text!(image, &format!("ExtMax{axis}"), EXT_MAX_XYZ[axis]);
            }
        }
        for (c, (name, color, range)) in [
            ("Insulin", "1 0 0", "10 900"),
            ("Anatomy", "1 1 1", "0 4000"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut channel = info.create_group(&format!("Channel {c}")).unwrap();
            text!(channel, "Name", name);
            text!(channel, "Color", color);
            text!(channel, "ColorRange", range);
        }
    }
    let mut data_set = file.create_group("DataSet").unwrap();
    for (level, (valid, stored, chunk)) in LEVELS.into_iter().enumerate() {
        let mut resolution = data_set
            .create_group(&format!("ResolutionLevel {level}"))
            .unwrap();
        let mut time = resolution.create_group("TimePoint 0").unwrap();
        for c in 0..2 {
            let mut channel = time.create_group(&format!("Channel {c}")).unwrap();
            text!(channel, "ImageSizeZ", valid[0]);
            text!(channel, "ImageSizeY", valid[1]);
            text!(channel, "ImageSizeX", valid[2]);
            let mut data = Vec::with_capacity(stored.iter().product());
            for z in 0..stored[0] {
                for y in 0..stored[1] {
                    for x in 0..stored[2] {
                        let inside = z < valid[0] && y < valid[1] && x < valid[2];
                        data.push(if inside {
                            value(level, c, z, y, x)
                        } else {
                            PAD
                        });
                    }
                }
            }
            channel
                .new_dataset_builder("Data")
                .shape(&stored.map(|n| n as u64))
                .chunk(&chunk.map(|n| n as u64))
                .deflate(2)
                .write::<u16>(&data)
                .unwrap();
        }
    }
    drop(data_set);
    file.flush().unwrap();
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
    .expect("convert synthetic ims");
}

fn settings() -> ConversionSettings {
    let mut settings = ConversionSettings::default();
    // distinct from the source chunks, to see which are used
    settings.tile_width = 8;
    settings.tile_height = 8;
    settings.chunk_depth = 4;
    settings.compression = CompressionSettings {
        codec: CompressionCodec::Zstd,
        level: Some(3),
    };
    settings.max_workers = 3;
    settings.overwrite = true;
    settings
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("synthetic.ims");
    write_ims(&input);
    (temp, input)
}

fn multiscale(output: &Path) -> Value {
    common::read_json(&output.join("zarr.json"))["attributes"]["ome"].clone()
}

#[test]
fn stored_imaris_levels_are_copied_with_their_extent_and_chunks() {
    let (temp, input) = fixture();
    let output = temp.path().join("default.ome.zarr");
    let mut settings = settings();
    settings.verify = true;
    convert(&input, &output, settings);

    let ome = multiscale(&output);
    let datasets = ome["multiscales"][0]["datasets"].as_array().unwrap();
    assert_eq!(datasets.len(), 2, "the stored pyramid, nothing generated");
    let ext_min_zyx = [EXT_MIN_XYZ[2], EXT_MIN_XYZ[1], EXT_MIN_XYZ[0]];
    let ext_max_zyx = [EXT_MAX_XYZ[2], EXT_MAX_XYZ[1], EXT_MAX_XYZ[0]];
    for (level, (valid, _, chunk)) in LEVELS.into_iter().enumerate() {
        let array = common::read_json(&output.join(format!("{level}/zarr.json")));
        assert_eq!(array["shape"], json!([1, 2, valid[0], valid[1], valid[2]]));
        assert_eq!(array["data_type"], "uint16");
        let clamped: Vec<usize> = (0..3).map(|axis| chunk[axis].min(valid[axis])).collect();
        assert_eq!(
            array["chunk_grid"]["configuration"]["chunk_shape"],
            json!([1, 1, clamped[0], clamped[1], clamped[2]]),
            "source chunks"
        );
        // scale = extent / size; translation = first voxel centre
        let scale: Vec<f64> = (0..3)
            .map(|axis| (ext_max_zyx[axis] - ext_min_zyx[axis]) / valid[axis] as f64)
            .collect();
        let translation: Vec<f64> = (0..3)
            .map(|axis| ext_min_zyx[axis] + 0.5 * scale[axis])
            .collect();
        let transforms = &datasets[level]["coordinateTransformations"];
        assert_eq!(
            transforms[0]["scale"],
            json!([1.0, 1.0, scale[0], scale[1], scale[2]])
        );
        assert_eq!(
            transforms[1]["translation"],
            json!([0.0, 0.0, translation[0], translation[1], translation[2]])
        );
        for c in 0..2 {
            let bytes = common::read_le(
                &output.join(level.to_string()),
                &[0, c as u64, 0, 0, 0],
                &[1, 1, valid[0] as u64, valid[1] as u64, valid[2] as u64],
            );
            let mut expected = Vec::new();
            for z in 0..valid[0] {
                for y in 0..valid[1] {
                    for x in 0..valid[2] {
                        expected.extend(value(level, c, z, y, x).to_le_bytes());
                    }
                }
            }
            assert_eq!(bytes, expected, "level {level} channel {c}: no padding");
        }
    }
    assert_eq!(
        datasets[0]["coordinateTransformations"][0]["scale"],
        json!([1.0, 1.0, 4.0, 1.5, 2.0])
    );

    let channels = &ome["omero"]["channels"];
    assert_eq!(channels[0]["label"], "Insulin");
    assert_eq!(channels[1]["label"], "Anatomy");
    assert_eq!(channels[0]["color"], "FF0000");
    assert_eq!(channels[0]["window"]["start"], 10.0);
    assert_eq!(channels[0]["window"]["end"], 900.0);
    let attrs = common::read_json(&output.join("zarr.json"))["attributes"].clone();
    assert_eq!(
        attrs["imaris_source"]["dataset_info_attributes"]["Channel 0"]["Name"],
        "Insulin"
    );

    let receipt = common::assert_receipt_matches_store(&output);
    assert_eq!(receipt["reader"], "imaris-hdf5");
    assert_eq!(receipt["verification"].as_array().unwrap().len(), 4);
    assert_eq!(
        receipt["images"][0]["channel_names"],
        json!(["Insulin", "Anatomy"])
    );
    assert_eq!(
        receipt["source_identity"]["size_bytes"],
        std::fs::metadata(&input).unwrap().len()
    );
}

#[test]
fn source_pyramid_can_be_regenerated_and_source_chunks_turned_off() {
    let (temp, input) = fixture();
    let output = temp.path().join("generated.ome.zarr");
    let mut settings = settings();
    settings.resolution_policy = ResolutionPolicy::TargetMinSize(256);
    settings.source_chunks = false;
    convert(&input, &output, settings);

    let ome = multiscale(&output);
    let datasets = ome["multiscales"][0]["datasets"].as_array().unwrap();
    // 20 x 40 x 50 at 4 x 1.5 x 2 um is already within the target size
    assert_eq!(datasets.len(), 1);
    assert_eq!(
        ome["multiscales"][0]["metadata"]["method"],
        "img2omezarr average downsampling"
    );
    let array = common::read_json(&output.join("0/zarr.json"));
    assert_eq!(
        array["chunk_grid"]["configuration"]["chunk_shape"],
        json!([1, 1, 4, 8, 8])
    );
    assert!(
        !output.join("conversion.json").exists(),
        "receipt only with verify"
    );

    let output = temp.path().join("explicit.ome.zarr");
    let mut settings = self::settings();
    settings.resolution_policy = ResolutionPolicy::ExplicitLevels(2);
    convert(&input, &output, settings);
    let ome = multiscale(&output);
    let level1 = common::read_json(&output.join("1/zarr.json"));
    // generated from level zero, not the stored (Z-halved) level
    assert_eq!(level1["shape"], json!([1, 2, 20, 20, 25]));
    assert_eq!(
        ome["multiscales"][0]["datasets"][1]["coordinateTransformations"][0]["scale"],
        json!([1.0, 1.0, 4.0, 3.0, 4.0])
    );
}
