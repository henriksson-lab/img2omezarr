#![cfg(feature = "core-bioformats")]

mod common;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use img2omezarr::convert::config::{
    CompressionCodec, CompressionSettings, ConversionSettings, ConvertJob, NgffVersion,
    OutputTarget, ResolutionPolicy,
};
use img2omezarr::convert::convert_many;
use img2omezarr::convert::ost;
use img2omezarr::convert::progress::NoProgress;
use serde_json::{json, Value};
use zarrs::array::{Array as ZarrArray, ArraySubset};
use zarrs::filesystem::FilesystemStore;

const RMD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ost version="3.3">
  <imageset id="im">
    <data>
      <sampleID>TEST01</sampleID>
      <tag name="4d" />
    </data>
    <_ostchild>
      <channel id="DIC" ostblobid="blob-chDIC">
        <data>
          <tbu_Binning>1</tbu_Binning>
          <resX>0.25</resX>
          <resY>0.25</resY>
          <resZ>0.5</resZ>
          <comression>100</comression>
          <comression>100</comression>
          <frame frame="10000"><exposuretime>35</exposuretime><timestamp>1188755541</timestamp></frame>
          <frame frame="10040"><exposuretime>35</exposuretime><timestamp>1188755585</timestamp></frame>
          <frame frame="10080"><exposuretime>36</exposuretime><timestamp>1188755626</timestamp></frame>
        </data>
      </channel>
      <channel id="GFP" ostblobid="blob-chGFP">
        <data>
          <tbu_Binning>2</tbu_Binning>
          <resX>0.5</resX>
          <resY>0.5</resY>
          <resZ>1.0</resZ>
          <frame frame="10000"><exposuretime>80</exposuretime><timestamp>1188755543</timestamp></frame>
          <frame frame="10080"><exposuretime>120</exposuretime><timestamp>1188755630</timestamp></frame>
          <frame frame="10120"><exposuretime>150</exposuretime><timestamp>1188755670</timestamp></frame>
        </data>
        <_ostchild>
          <nuclineage id="lin"><data><nuc name="ABa"><pos f="10000" x="1" y="1" z="1" r="1"/></nuc></data></nuclineage>
        </_ostchild>
      </channel>
      <channel id="RFP" ostblobid="blob-chRFP"><data><resX>0.5</resX></data></channel>
    </_ostchild>
  </imageset>
</ost>
"#;

/// DIC: 3 frames x 3 slices of 20x14 PNG, slice (10040, 1) missing.
/// GFP: 2 frames x 2 slices of 10x7 JPEG (frame 10120 has metadata only).
fn recording() -> Vec<(String, Vec<u8>)> {
    let mut files = vec![("rmd.ostxml".to_string(), RMD.as_bytes().to_vec())];
    for (t, frame) in [10000, 10040, 10080].into_iter().enumerate() {
        for z in 0..3 {
            if (frame, z) == (10040, 1) {
                continue;
            }
            files.push((
                format!("blob-chDIC/{frame:08}/b{z:08}.png"),
                png(&dic_plane(t, z), 20, 14),
            ));
        }
    }
    for frame in [10000, 10080] {
        for z in 0..2 {
            let plane: Vec<u8> = (0..70).map(|i| (60 + i + z * 40) as u8).collect();
            files.push((
                format!("blob-chGFP/{frame:08}/b{z:08}.jpg"),
                jpeg(&plane, 10, 7),
            ));
        }
    }
    files.push(("data/4drecspec.txt".into(), b"slicenum\t3;\n".to_vec()));
    files
}

fn dic_plane(t: usize, z: usize) -> Vec<u8> {
    (0..20 * 14)
        .map(|i| ((i * 7 + t * 31 + z * 13) % 251) as u8)
        .collect()
}

fn png(plane: &[u8], width: u32, height: u32) -> Vec<u8> {
    let image = image::GrayImage::from_raw(width, height, plane.to_vec()).unwrap();
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn jpeg(plane: &[u8], width: u32, height: u32) -> Vec<u8> {
    let image = image::GrayImage::from_raw(width, height, plane.to_vec()).unwrap();
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
    out.into_inner()
}

fn write_dir(root: &Path) {
    for (name, bytes) in recording() {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

fn write_zip(path: &Path) {
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.add_directory("TEST01.ost/", options).unwrap();
    for (name, bytes) in recording() {
        zip.start_file(format!("TEST01.ost/{name}"), options)
            .unwrap();
        zip.write_all(&bytes).unwrap();
    }
    zip.finish().unwrap();
}

fn settings(version: NgffVersion) -> ConversionSettings {
    let mut settings = ConversionSettings::default();
    settings.ngff_version = version;
    settings.tile_width = 8;
    settings.tile_height = 8;
    settings.chunk_depth = 2;
    settings.resolution_policy = ResolutionPolicy::TargetMinSize(8);
    settings.compression = CompressionSettings {
        codec: CompressionCodec::None,
        level: None,
    };
    settings.max_workers = 3;
    settings.overwrite = true;
    settings
}

fn convert(input: &Path, output: &Path, version: NgffVersion) {
    convert_many(
        vec![ConvertJob {
            input: input.to_path_buf(),
            output: OutputTarget::Local(output.to_path_buf()),
        }],
        settings(version),
        NoProgress,
    )
    .expect("convert OST");
}

fn attributes(path: &Path) -> Value {
    let group: Value = serde_json::from_slice(&fs::read(path.join("zarr.json")).unwrap()).unwrap();
    group["attributes"].clone()
}

fn read_u8(output: &Path, node: &str, start: [u64; 5], shape: [u64; 5]) -> Vec<u8> {
    let store = Arc::new(FilesystemStore::new(output).unwrap());
    let array = ZarrArray::open(store, node).unwrap();
    array
        .retrieve_array_subset::<Vec<u8>>(
            &ArraySubset::new_with_start_shape(start.to_vec(), shape.to_vec()).unwrap(),
        )
        .unwrap()
}

#[test]
fn ost_directory_becomes_one_multiscale_image_per_channel() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("TEST01.ost");
    write_dir(&input);
    let output = temp.path().join("TEST01.ome.zarr");
    convert(&input, &output, NgffVersion::V05);

    let root = attributes(&output);
    assert_eq!(root["ome"]["bioformats2raw.layout"], 3);
    let recording = &root["img2omezarr"]["ost"];
    assert_eq!(recording["recording"], "TEST01");
    assert_eq!(recording["imageset"]["sampleID"], "TEST01");
    assert_eq!(
        recording["images"][0]["shape_tczyx"],
        json!([3, 1, 3, 14, 20])
    );
    assert_eq!(
        recording["images"][1]["shape_tczyx"],
        json!([2, 1, 2, 7, 10])
    );
    assert_eq!(recording["objects"][0]["type"], "nuclineage");
    let notes = recording["notes"].to_string();
    assert!(notes.contains("RFP has no slice files"), "{notes}");
    assert!(notes.contains("10120"), "{notes}");
    assert_eq!(
        attributes(&output.join("OME"))["ome"]["series"],
        json!(["DIC", "GFP"])
    );
    assert_eq!(
        fs::read(output.join(ost::METADATA_FILE)).unwrap(),
        RMD.as_bytes()
    );

    // DIC: exact PNG samples, the missing slice as zeros.
    for t in 0..3 {
        for z in 0..3 {
            let plane = read_u8(&output, "/DIC/0", [t, 0, z, 0, 0], [1, 1, 1, 14, 20]);
            if (t, z) == (1, 1) {
                assert!(plane.iter().all(|&value| value == 0));
            } else {
                assert_eq!(plane, dic_plane(t as usize, z as usize), "t {t} z {z}");
            }
        }
    }
    let dic = attributes(&output.join("DIC"));
    let multiscale = &dic["ome"]["multiscales"][0];
    assert_eq!(multiscale["axes"][0]["unit"], "second");
    assert_eq!(multiscale["axes"][4]["unit"], "micrometer");
    let level0 = &multiscale["datasets"][0]["coordinateTransformations"];
    assert_eq!(level0[0]["scale"], json!([40.0, 1.0, 0.5, 0.25, 0.25]));
    assert_eq!(
        level0[1]["translation"],
        json!([10000.0, 0.0, 0.0, 0.125, 0.125])
    );
    let level1 = &multiscale["datasets"][1]["coordinateTransformations"];
    assert_eq!(level1[0]["scale"], json!([40.0, 1.0, 0.5, 0.5, 0.5]));
    assert_eq!(
        level1[1]["translation"],
        json!([10000.0, 0.0, 0.0, 0.25, 0.25])
    );
    let ost = &dic["img2omezarr"]["ost"];
    assert_eq!(ost["frames"]["frame"], json!([10000, 10040, 10080]));
    assert_eq!(
        ost["frames"]["timestamp"],
        json!([1188755541, 1188755585, 1188755626])
    );
    assert_eq!(ost["frames"]["exposuretime"], json!([35, 35, 36]));
    assert_eq!(ost["frames"]["slices"], json!([3, 2, 3]));
    assert_eq!(ost["missing_planes"], json!([[1, 1]]));
    assert_eq!(ost["metadata"]["comression"], 100);
    assert_eq!(dic["ome"]["omero"]["channels"][0]["label"], "DIC");

    // Level 1 is the rounded 2x2 mean of level 0.
    let full = read_u8(&output, "/DIC/0", [0, 0, 0, 0, 0], [1, 1, 1, 14, 20]);
    let half = read_u8(&output, "/DIC/1", [0, 0, 0, 0, 0], [1, 1, 1, 7, 10]);
    let mean = (u32::from(full[0]) + u32::from(full[1]) + u32::from(full[20]) + u32::from(full[21]))
        as f64
        / 4.0;
    assert_eq!(f64::from(half[0]), mean.round());

    // GFP: its own frames, exposure and spacing; JPEG decoded as `decode_slice` does.
    let gfp = attributes(&output.join("GFP"));
    let ost = &gfp["img2omezarr"]["ost"];
    assert_eq!(ost["frames"]["frame"], json!([10000, 10080]));
    assert_eq!(ost["frames"]["exposuretime"], json!([80, 120]));
    assert_eq!(ost["metadata"]["tbu_Binning"], 2);
    let level0 = &gfp["ome"]["multiscales"][0]["datasets"][0]["coordinateTransformations"];
    assert_eq!(level0[0]["scale"], json!([80.0, 1.0, 1.0, 0.5, 0.5]));
    assert_eq!(gfp["ome"]["omero"]["channels"][0]["color"], "00FF00");
    let file = input.join("blob-chGFP/00010080/b00000001.jpg");
    let expected = ost::decode_slice(&fs::read(&file).unwrap(), "b00000001.jpg").unwrap();
    assert_eq!(
        read_u8(&output, "/GFP/0", [1, 0, 1, 0, 0], [1, 1, 1, 7, 10]),
        expected.bytes
    );
    let source: Vec<u8> = (0..70).map(|i| (60 + i + 40) as u8).collect();
    let error = expected
        .bytes
        .iter()
        .zip(&source)
        .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
        .max()
        .unwrap();
    assert!(error <= 12, "JPEG error {error}");
}

#[test]
fn ost_06_uses_a_scene_and_exact_per_channel_time_coordinates() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("TEST01.ost");
    write_dir(&input);
    let output = temp.path().join("v06.ome.zarr");
    convert(&input, &output, NgffVersion::V06);

    let root = attributes(&output);
    assert_eq!(root["ome"]["version"], "0.6");
    let transforms = root["ome"]["scene"]["coordinateTransformations"]
        .as_array()
        .unwrap();
    assert_eq!(transforms.len(), 2);
    assert_eq!(transforms[0]["input"]["path"], "DIC");
    assert_eq!(transforms[1]["input"]["path"], "GFP");

    let dic = attributes(&output.join("DIC"));
    let multiscale = &dic["ome"]["multiscales"][0];
    assert!(multiscale.get("axes").is_none());
    assert_eq!(multiscale["coordinateSystems"][0]["axes"][0]["name"], "t");
    assert_eq!(
        multiscale["coordinateTransformations"][0]["type"],
        "byDimension"
    );
    assert_eq!(
        multiscale["coordinateTransformations"][0]["transformations"][0]["transformation"]["path"],
        "coordinateTransformations/time"
    );
    let regular = &multiscale["datasets"][0]["coordinateTransformations"][0];
    assert_eq!(regular["type"], "sequence");
    assert_eq!(
        regular["transformations"][0]["scale"],
        json!([1.0, 1.0, 0.5, 0.25, 0.25])
    );
    assert_eq!(
        regular["transformations"][1]["translation"],
        json!([0.0, 0.0, 0.0, 0.125, 0.125])
    );

    let store = Arc::new(FilesystemStore::new(&output).unwrap());
    let dic_times = ZarrArray::open(store.clone(), "/DIC/coordinateTransformations/time/0")
        .unwrap()
        .retrieve_array_subset::<Vec<f64>>(&ArraySubset::new_with_shape(vec![3, 1]))
        .unwrap();
    let gfp_times = ZarrArray::open(store, "/GFP/coordinateTransformations/time/0")
        .unwrap()
        .retrieve_array_subset::<Vec<f64>>(&ArraySubset::new_with_shape(vec![2, 1]))
        .unwrap();
    assert_eq!(dic_times, [10000.0, 10040.0, 10080.0]);
    assert_eq!(gfp_times, [10000.0, 10080.0]);
    if let Some(destination) = std::env::var_os("IMG2OMEZARR_NGFF06_FIXTURE") {
        let destination = std::path::PathBuf::from(destination);
        assert!(!destination.exists(), "fixture destination already exists");
        copy_tree(&output, &destination);
    }
}

#[test]
fn ost_05_metadata_migration_is_dry_run_safe_byte_preserving_and_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("TEST01.ost");
    write_dir(&input);
    let output = temp.path().join("migrated.ome.zarr");
    convert(&input, &output, NgffVersion::V05);

    let label_root = output.join("DIC/labels/endrov");
    fs::create_dir_all(label_root.join("0/c/0/0/0/0")).unwrap();
    fs::write(label_root.join("0/c/0/0/0/0/0"), [7, 8, 9]).unwrap();
    fs::write(
        output.join("DIC/labels/zarr.json"),
        serde_json::to_vec(&json!({"zarr_format":3,"node_type":"group","attributes":{"ome":{"version":"0.5","labels":["endrov"]}}})).unwrap(),
    ).unwrap();
    fs::write(
        label_root.join("zarr.json"),
        serde_json::to_vec(&json!({"zarr_format":3,"node_type":"group","attributes":{
            "ome":{"version":"0.5","multiscales":[{"axes":[
                {"name":"t","type":"time","unit":"second"},{"name":"z","type":"space","unit":"micrometer"},
                {"name":"y","type":"space","unit":"micrometer"},{"name":"x","type":"space","unit":"micrometer"}
            ],"datasets":[{"path":"0","coordinateTransformations":[]},{"path":"1","coordinateTransformations":[]}]}]},
            "image-label":{"version":"0.5","source":{"image":"../../"}}
        }})).unwrap(),
    ).unwrap();

    let root_before = fs::read(output.join("zarr.json")).unwrap();
    let dic_chunk_before = fs::read(output.join("DIC/0/c/0/0/0/0/0")).unwrap();
    let label_chunk_before = fs::read(label_root.join("0/c/0/0/0/0/0")).unwrap();
    let dry = ost::migrate::migrate_recording(&output, true).unwrap();
    assert!(dry.dry_run);
    assert!(!dry.already_migrated);
    assert_eq!(fs::read(output.join("zarr.json")).unwrap(), root_before);
    assert!(!output.join(".ngff06-backup").exists());

    let migrated = ost::migrate::migrate_recording(&output, false).unwrap();
    assert!(!migrated.dry_run);
    assert!(!migrated.already_migrated);
    assert_eq!(attributes(&output)["ome"]["version"], "0.6");
    assert_eq!(
        attributes(&output.join("DIC"))["ome"]["multiscales"][0]["coordinateSystems"][0]["axes"][0]
            ["name"],
        "t"
    );
    assert_eq!(
        fs::read(output.join("DIC/0/c/0/0/0/0/0")).unwrap(),
        dic_chunk_before
    );
    assert_eq!(
        fs::read(label_root.join("0/c/0/0/0/0/0")).unwrap(),
        label_chunk_before
    );
    assert_eq!(attributes(&label_root)["ome"]["version"], "0.6");
    assert_eq!(attributes(&label_root)["image-label"]["version"], "0.6");
    assert_eq!(
        fs::read(output.join(".ngff06-backup/zarr.json")).unwrap(),
        root_before
    );
    let store = Arc::new(FilesystemStore::new(&output).unwrap());
    let times = ZarrArray::open(store, "/DIC/coordinateTransformations/time/0")
        .unwrap()
        .retrieve_array_subset::<Vec<f64>>(&ArraySubset::new_with_shape(vec![3, 1]))
        .unwrap();
    assert_eq!(times, [10000.0, 10040.0, 10080.0]);

    let again = ost::migrate::migrate_recording(&output, false).unwrap();
    assert!(again.already_migrated);
    assert_eq!(again.manifest_sha256, migrated.manifest_sha256);
}

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn ost_zip_is_read_in_place_and_matches_the_directory() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("TEST01.ost");
    write_dir(&dir);
    let zip = temp.path().join("TEST01.ost.zip");
    write_zip(&zip);
    let from_dir = temp.path().join("dir.ome.zarr");
    let from_zip = temp.path().join("zip.ome.zarr");
    convert(&dir, &from_dir, NgffVersion::V05);
    convert(&zip, &from_zip, NgffVersion::V05);
    for node in ["/DIC/0", "/DIC/1", "/GFP/0"] {
        let store = Arc::new(FilesystemStore::new(&from_dir).unwrap());
        let shape = ZarrArray::open(store, node).unwrap().shape().to_vec();
        let shape: [u64; 5] = shape.try_into().unwrap();
        assert_eq!(
            read_u8(&from_dir, node, [0; 5], shape),
            read_u8(&from_zip, node, [0; 5], shape),
            "{node}"
        );
    }
    assert_eq!(
        attributes(&from_zip.join("GFP"))["img2omezarr"],
        attributes(&from_dir.join("GFP"))["img2omezarr"]
    );
    assert_eq!(
        fs::read(from_zip.join(ost::METADATA_FILE)).unwrap(),
        RMD.as_bytes()
    );
}

#[test]
fn ost_converts_to_ngff_04() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("TEST01.ost");
    write_dir(&input);
    let output = temp.path().join("v04.ome.zarr");
    let mut settings = settings(NgffVersion::V04);
    settings.compression = CompressionSettings {
        codec: CompressionCodec::Blosc,
        level: Some(5),
    };
    convert_many(
        vec![ConvertJob {
            input,
            output: OutputTarget::Local(output.clone()),
        }],
        settings,
        NoProgress,
    )
    .unwrap();
    let attrs: Value =
        serde_json::from_slice(&fs::read(output.join("DIC/.zattrs")).unwrap()).unwrap();
    assert_eq!(attrs["multiscales"][0]["version"], "0.4");
    assert_eq!(attrs["img2omezarr"]["ost"]["frames"]["frame"][2], 10080);
    assert_eq!(
        read_u8(&output, "/DIC/0", [2, 0, 2, 0, 0], [1, 1, 1, 14, 20]),
        dic_plane(2, 2)
    );
}

#[test]
fn verified_ost_conversion_has_a_receipt_matching_the_store() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("TEST01.ost");
    write_dir(&input);
    let output = temp.path().join("verified.ome.zarr");
    let mut settings = settings(NgffVersion::V05);
    settings.verify = true;
    convert_many(
        vec![ConvertJob {
            input,
            output: OutputTarget::Local(output.clone()),
        }],
        settings,
        NoProgress,
    )
    .unwrap();
    let receipt = common::assert_receipt_matches_store(&output);
    assert_eq!(receipt["reader"], "endrov-ost");
    let images: Vec<&str> = receipt["verification"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["image"].as_str().unwrap())
        .collect();
    assert!(
        images.contains(&"DIC") && images.contains(&"GFP"),
        "{images:?}"
    );
}
