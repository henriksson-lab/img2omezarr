#![cfg(feature = "core-bioformats")]
use bioformats_rs::{ImageMetadata, OmeImage, OmeMetadata, PixelType};
use img2omezarr::convert::{
    axes::{Axis, AxisName},
    config::{ConversionSettings, Downsampling},
    metadata::series_attributes,
    planner::{ResolutionLevel, ResolutionSource},
};
use serde_json::{json, Value};
fn attrs(method: Downsampling, source: ResolutionSource) -> Value {
    attrs_with_calibration(method, source, true)
}
fn attrs_with_calibration(
    method: Downsampling,
    source: ResolutionSource,
    calibrated: bool,
) -> Value {
    let axes: Vec<_> = [
        AxisName::T,
        AxisName::C,
        AxisName::Z,
        AxisName::Y,
        AxisName::X,
    ]
    .into_iter()
    .map(|name| Axis {
        name,
        length: 8,
        chunk: 4,
    })
    .collect();
    let levels = [
        ResolutionLevel {
            index: 0,
            scale_z: 1,
            scale_y: 1,
            scale_x: 1,
            size_z: 8,
            size_y: 8,
            size_x: 8,
            source: ResolutionSource::Generated,
        },
        ResolutionLevel {
            index: 1,
            scale_z: 2,
            scale_y: 4,
            scale_x: 4,
            size_z: 4,
            size_y: 2,
            size_x: 2,
            source,
        },
    ];
    let ome = OmeMetadata {
        images: vec![OmeImage {
            physical_size_x: Some(0.5),
            physical_size_y: Some(1.5),
            physical_size_z: Some(5.0),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut settings = ConversionSettings::default();
    settings.downsampling = method;
    series_attributes(
        &settings,
        0,
        &ImageMetadata::default(),
        calibrated.then_some(&ome),
        &axes,
        &levels,
        None,
        None,
    )
}
fn translation(v: &Value, level: usize) -> Value {
    v["ome"]["multiscales"][0]["datasets"][level]["coordinateTransformations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["type"] == "translation")
        .map(|r| r["translation"].clone())
        .unwrap_or(json!([0, 0, 0, 0, 0]))
}
#[test]
fn generated_means_are_located_at_the_native_sample_centroid() {
    let v = attrs(Downsampling::Average, ResolutionSource::Generated);
    assert_eq!(translation(&v, 0), json!([0, 0, 0, 0, 0]));
    // Independent mean of each contributing native coordinate, including Z.
    let x = [0.0, 0.5, 1.0, 1.5].iter().sum::<f64>() / 4.0;
    let y = [0.0, 1.5, 3.0, 4.5].iter().sum::<f64>() / 4.0;
    let z = [0.0, 5.0].iter().sum::<f64>() / 2.0;
    assert_eq!(translation(&v, 1), json!([0.0, 0.0, z, y, x]));
}
#[test]
fn nearest_levels_keep_their_previous_origin() {
    assert_eq!(
        translation(
            &attrs(Downsampling::Nearest, ResolutionSource::Generated),
            1
        ),
        json!([0, 0, 0, 0, 0])
    );
}
#[test]
fn reused_source_levels_span_level_zero_extent_from_their_first_voxel_centre() {
    // Level zero spans 8 voxels from -pitch/2: scale = extent / size and
    // translation = first voxel centre, whatever the downsampling setting.
    for method in [Downsampling::Average, Downsampling::Nearest] {
        let v = attrs(method, ResolutionSource::Source(1));
        let scale =
            &v["ome"]["multiscales"][0]["datasets"][1]["coordinateTransformations"][0]["scale"];
        let (z, y, x) = (5.0 * 8.0 / 4.0, 1.5 * 8.0 / 2.0, 0.5 * 8.0 / 2.0);
        assert_eq!(scale, &json!([1.0, 1.0, z, y, x]));
        assert_eq!(
            translation(&v, 1),
            json!([0.0, 0.0, -2.5 + z / 2.0, -0.75 + y / 2.0, -0.25 + x / 2.0])
        );
    }
}
#[test]
fn odd_sized_xy_buffers_keep_every_partial_edge_bin() {
    use img2omezarr::convert::downsample::downsample_bytes;
    let pixels: Vec<u8> = (0..15).collect();
    assert_eq!(
        downsample_bytes(
            &pixels,
            5,
            3,
            PixelType::Uint8,
            true,
            2,
            Downsampling::Average
        ),
        vec![3, 5, 7, 11, 13, 14]
    );
    assert_eq!(
        downsample_bytes(
            &pixels,
            5,
            3,
            PixelType::Uint8,
            true,
            2,
            Downsampling::Nearest
        ),
        vec![0, 2, 4, 10, 12, 14]
    );
}

#[test]
fn uncalibrated_means_still_use_native_voxel_centre_coordinates() {
    let mean = attrs_with_calibration(Downsampling::Average, ResolutionSource::Generated, false);
    assert_eq!(translation(&mean, 0), json!([0, 0, 0, 0, 0]));
    // Means of explicitly enumerated native support coordinates, not calibrated pitches.
    let xy = [0.0, 1.0, 2.0, 3.0].iter().sum::<f64>() / 4.0;
    let z = [0.0, 1.0].iter().sum::<f64>() / 2.0;
    assert_eq!(translation(&mean, 1), json!([0.0, 0.0, z, xy, xy]));
    let nearest = attrs_with_calibration(Downsampling::Nearest, ResolutionSource::Generated, false);
    assert_eq!(translation(&nearest, 1), json!([0, 0, 0, 0, 0]));
}

#[test]
fn floating_impulses_distinguish_block_means_from_first_sample_decimation() {
    use img2omezarr::convert::downsample::downsample_bytes;
    // One interior off-grid impulse and one clipped-edge impulse. A mean must
    // retain their energy in their support bins; decimation samples only bin starts.
    let (width, height) = (9usize, 7usize);
    let mut native = vec![0.0_f64; width * height];
    native[width + 3] = 64.0;
    native[6 * width + 8] = 128.0;
    let bytes: Vec<u8> = native.iter().flat_map(|v| v.to_le_bytes()).collect();
    for factor in [2usize, 4] {
        for method in [Downsampling::Average, Downsampling::Nearest] {
            let encoded = downsample_bytes(
                &bytes,
                width,
                height,
                PixelType::Float64,
                true,
                factor,
                method,
            );
            let values: Vec<f64> = encoded
                .chunks_exact(8)
                .map(|b| f64::from_le_bytes(b.try_into().unwrap()))
                .collect();
            let out_width = width.div_ceil(factor);
            let out_height = height.div_ceil(factor);
            assert_eq!(values.len(), out_width * out_height);
            for oy in 0..out_height {
                for ox in 0..out_width {
                    let expected = if method == Downsampling::Nearest {
                        native[(oy * factor) * width + ox * factor]
                    } else {
                        let support: Vec<f64> = (0..height)
                            .flat_map(|y| (0..width).map(move |x| (x, y)))
                            .filter(|&(x, y)| x / factor == ox && y / factor == oy)
                            .map(|(x, y)| native[y * width + x])
                            .collect();
                        support.iter().sum::<f64>() / support.len() as f64
                    };
                    assert_eq!(
                        values[oy * out_width + ox],
                        expected,
                        "factor={factor}, method={method:?}, at={ox},{oy}"
                    );
                }
            }
        }
    }
}
