#![cfg(feature = "core-bioformats")]

use bioformats_rs::{ImageMetadata, MetadataValue, OmeImage, OmeMetadata};
use img2omezarr::convert::{
    axes::tczyx_axes, config::ConversionSettings, metadata::series_attributes,
    planner::source_resolution_level,
};

fn attributes(incucyte: bool, time: Option<f64>) -> serde_json::Value {
    let mut meta = ImageMetadata {
        size_x: 1408,
        size_y: 1040,
        size_t: 27,
        size_c: 2,
        ..Default::default()
    };
    if incucyte {
        meta.series_metadata.insert(
            "reader".into(),
            MetadataValue::String("IncucyteReader".into()),
        );
    }
    let ome = OmeMetadata {
        images: vec![OmeImage {
            physical_size_x: Some(1.244),
            physical_size_y: Some(1.244),
            time_increment: time,
            ..Default::default()
        }],
        ..Default::default()
    };
    let axes = tczyx_axes(27, 2, 1, 1040, 1408, 512, 512, 1);
    let levels = [
        source_resolution_level(0, 0, 1408, 1040, 1408, 1040),
        source_resolution_level(1, 5, 1408, 1040, 44, 33),
    ];
    series_attributes(
        &ConversionSettings::default(),
        0,
        &meta,
        Some(&ome),
        &axes,
        &levels,
        None,
        None,
    )
}

#[test]
fn incucyte_source_pyramid_keeps_exact_odd_height_extent_and_nominal_scan_seconds() {
    let a = attributes(true, Some(7200.0));
    let m = &a["ome"]["multiscales"][0];
    assert_eq!(m["axes"][0]["unit"], "second");
    let scale = &m["datasets"][1]["coordinateTransformations"][0]["scale"];
    assert_eq!(scale[0], 7200.0);
    assert!((scale[3].as_f64().unwrap() - 1.244 * 1040.0 / 33.0).abs() < 1e-10);
    assert_eq!(scale[4], 1.244 * 32.0);
    assert_eq!(m["metadata"]["method"], "source pyramid (pixels reused)");
}

#[test]
fn every_stored_pyramid_level_spans_the_level_zero_extent() {
    // Not only Incucyte: a stored level's scale is extent / size, not a
    // rounded nominal factor, and it starts at its first voxel centre.
    let a = attributes(false, None);
    let m = &a["ome"]["multiscales"][0];
    assert!(m["axes"][0].get("unit").is_none());
    let transforms = &m["datasets"][1]["coordinateTransformations"];
    let scale_y = 1.244 * 1040.0 / 33.0;
    assert_eq!(transforms[0]["scale"][3], scale_y);
    assert_eq!(
        transforms[1]["translation"][3],
        -1.244 / 2.0 + scale_y / 2.0
    );
}

#[test]
fn unavailable_or_invalid_time_spacing_stays_in_frame_units() {
    for time in [
        None,
        Some(0.0),
        Some(-1.0),
        Some(f64::NAN),
        Some(f64::INFINITY),
    ] {
        let a = attributes(true, time);
        let m = &a["ome"]["multiscales"][0];
        assert!(m["axes"][0].get("unit").is_none());
        assert_eq!(
            m["datasets"][0]["coordinateTransformations"][0]["scale"][0],
            1.0
        );
    }
}
