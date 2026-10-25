//! The standard OME source: `Plane.PositionX/Y/Z` and `StageLabel`, as
//! bioformats-rs returns them.
//!
//! The plane is the image's first one (`TheZ=0 TheC=0 TheT=0`, else the
//! first listed), whose z is the first voxel's. An axis the plane lacks is
//! taken from the `StageLabel`. Each value comes with the unit Bio-Formats
//! gives it (`Plane.PositionXUnit`, `StageLabel.XUnit`, as bioformats-rs
//! reports them): a length is converted to micrometres here (and to the
//! image's unit when placed); `reference frame` and `pixel` are not
//! physical, so such a reading places nothing; an unknown symbol is refused.
//! A value whose reader recorded no unit is taken as micrometres, and the
//! provenance says so.

use std::path::Path;

use bioformats_rs::{ImageMetadata, OmeImage, OmeMetadata};

use super::lavision::{self, LaVisionSource};
use super::{file_name, unit_exponent, StageReading, StageUnitIssue, Tile};
use crate::convert::metadata::{physical_sizes_xyz, spatial_sizes_calibrated};
use crate::convert::reader::BioformatsImageSource;

/// A tile per selected series of an open input, with its stage reading.
pub fn tiles(
    source: &mut BioformatsImageSource,
    input: &Path,
    selected: &[usize],
) -> anyhow::Result<Vec<Tile>> {
    let ome = source.ome_metadata();
    let mut tiles = Vec::with_capacity(selected.len());
    for &series in selected {
        source.set_series(series)?;
        source.set_resolution(0)?;
        let meta = source.metadata();
        tiles.push(tile(input, series, &meta, ome.as_ref()));
    }
    Ok(tiles)
}

pub fn tile(input: &Path, series: usize, meta: &ImageMetadata, ome: Option<&OmeMetadata>) -> Tile {
    let image = ome.and_then(|ome| ome.images.get(series));
    let [x, y, z] = physical_sizes_xyz(image, meta);
    // as `series_attributes` writes the axes
    let unit = spatial_sizes_calibrated(image).then(|| "micrometer".to_string());
    Tile {
        name: file_name(input),
        path: input.to_path_buf(),
        series: Some(series),
        shape: [
            u64::from(meta.size_z.max(1)),
            u64::from(meta.size_y.max(1)),
            u64::from(meta.size_x.max(1)),
        ],
        scale: [z, y, x],
        units: [unit.clone(), unit.clone(), unit],
        stage: image.and_then(stage_reading),
        lavision: lavision_source(input, meta),
    }
}

/// The LaVision side of an input: its name, and the vendor XML in its
/// `ImageDescription`, when that is LaVision's.
fn lavision_source(input: &Path, meta: &ImageMetadata) -> Option<LaVisionSource> {
    let xml = meta
        .series_metadata
        .get("ImageDescription")
        .map(ToString::to_string)
        .and_then(|text| lavision::parse(&text));
    Some(LaVisionSource {
        file_name: file_name(input),
        xml,
    })
}

/// The stage position of an image's first plane, completed from its
/// `StageLabel`.
pub fn stage_reading<'a>(image: &'a OmeImage) -> Option<StageReading> {
    let plane = image
        .planes
        .iter()
        .find(|plane| plane.the_z == 0 && plane.the_c == 0 && plane.the_t == 0)
        .or_else(|| image.planes.first());
    let from_plane = plane.map_or([(None, None); 3], |plane| {
        [
            (plane.position_x, plane.position_x_unit.as_deref()),
            (plane.position_y, plane.position_y_unit.as_deref()),
            (plane.position_z, plane.position_z_unit.as_deref()),
        ]
    });
    let label = image.stage_label.as_ref();
    let from_label = label.map_or([(None, None); 3], |label| {
        [
            (label.x, label.x_unit.as_deref()),
            (label.y, label.y_unit.as_deref()),
            (label.z, label.z_unit.as_deref()),
        ]
    });
    let mut chosen: [Option<(f64, Option<&str>)>; 3] = [None; 3];
    let mut parts = Vec::new();
    let mut label_axes = Vec::new();
    for axis in 0..3 {
        let finite = |(value, unit): (Option<f64>, Option<&'a str>)| {
            value
                .filter(|value| value.is_finite())
                .map(|value| (value, unit))
        };
        if let Some(found) = finite(from_plane[axis]) {
            chosen[axis] = Some(found);
        } else if let Some(found) = finite(from_label[axis]) {
            chosen[axis] = Some(found);
            label_axes.push(["x", "y", "z"][axis]);
        }
    }
    if chosen.iter().all(Option::is_none) {
        return None;
    }
    if label_axes.len() < chosen.iter().flatten().count() {
        let plane = plane.expect("a plane gave a position");
        parts.push(format!(
            "Plane TheZ={} TheC={} TheT={}",
            plane.the_z, plane.the_c, plane.the_t
        ));
    }
    if !label_axes.is_empty() {
        let name = label
            .and_then(|label| label.name.as_deref())
            .map(|name| format!(" \"{name}\""))
            .unwrap_or_default();
        parts.push(format!("StageLabel{name} ({})", label_axes.join(", ")));
    }
    // Each value to micrometres by its own unit.
    let mut xyz = [None; 3];
    let mut shown = Vec::new();
    let mut assumed = false;
    let mut issue = None;
    for axis in 0..3 {
        let name = ["x", "y", "z"][axis];
        let Some((value, unit)) = chosen[axis] else {
            shown.push(format!("{name} -"));
            continue;
        };
        match unit {
            None => {
                assumed = true;
                xyz[axis] = Some(value);
                shown.push(format!("{name} {value}"));
            }
            Some(unit) => {
                shown.push(format!("{name} {value} {unit}"));
                match unit_exponent(unit) {
                    Some(exponent) => xyz[axis] = Some(value * 10f64.powi(exponent + 6)),
                    None if matches!(unit, "reference frame" | "pixel") => {
                        issue.get_or_insert(StageUnitIssue::NotALength(unit.to_string()));
                    }
                    None => {
                        issue = Some(StageUnitIssue::Unknown(unit.to_string()));
                    }
                }
            }
        }
    }
    Some(StageReading {
        xyz,
        unit: "micrometer".to_string(),
        detail: format!(
            "{}: stage {}{}",
            parts.join(" + "),
            shown.join(", "),
            if assumed {
                " (unit not reported by the reader; micrometer assumed)"
            } else {
                ""
            }
        ),
        unit_issue: issue,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bioformats_rs::common::ome_metadata::OmeStageLabel;
    use bioformats_rs::OmePlane;

    #[test]
    fn plane_positions_fall_back_to_the_stage_label() {
        let mut image = OmeImage::default();
        assert!(stage_reading(&image).is_none());
        image.planes = vec![
            OmePlane {
                the_z: 1,
                position_x: Some(9.0),
                ..Default::default()
            },
            OmePlane {
                the_z: 0,
                position_x: Some(10.0),
                position_y: Some(-4.0),
                ..Default::default()
            },
        ];
        image.stage_label = Some(OmeStageLabel {
            name: Some("A1".into()),
            x: Some(1.0),
            z: Some(7.0),
            ..Default::default()
        });
        let reading = stage_reading(&image).unwrap();
        assert_eq!(reading.xyz, [Some(10.0), Some(-4.0), Some(7.0)]);
        assert!(
            reading.detail.contains("Plane TheZ=0"),
            "{}",
            reading.detail
        );
        assert!(
            reading.detail.contains("StageLabel \"A1\" (z)"),
            "{}",
            reading.detail
        );
    }

    fn plane(x: f64, unit: Option<&str>) -> OmeImage {
        OmeImage {
            planes: vec![OmePlane {
                position_x: Some(x),
                position_y: Some(2.0 * x),
                position_x_unit: unit.map(str::to_string),
                position_y_unit: unit.map(str::to_string),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn plane_positions_are_converted_by_their_own_units() {
        // a length unit: to micrometres, exactly
        let reading = stage_reading(&plane(1.5, Some("mm"))).unwrap();
        assert_eq!(reading.xyz, [Some(1500.0), Some(3000.0), None]);
        assert_eq!(reading.unit_issue, None);
        assert!(reading.detail.contains("x 1.5 mm"), "{}", reading.detail);
        assert!(!reading.detail.contains("assumed"), "{}", reading.detail);
        let reading = stage_reading(&plane(250.0, Some("nm"))).unwrap();
        assert_eq!(reading.xyz[0], Some(0.25));
        let reading = stage_reading(&plane(7.0, Some("µm"))).unwrap();
        assert_eq!(reading.xyz[0], Some(7.0));
        // per axis: the label's unit for the label's axis
        let mut image = plane(3.0, Some("µm"));
        image.stage_label = Some(OmeStageLabel {
            z: Some(0.002),
            z_unit: Some("m".into()),
            ..Default::default()
        });
        let reading = stage_reading(&image).unwrap();
        assert_eq!(reading.xyz, [Some(3.0), Some(6.0), Some(2000.0)]);
        // no unit recorded: micrometres, said so
        let reading = stage_reading(&plane(4.0, None)).unwrap();
        assert_eq!(reading.xyz[0], Some(4.0));
        assert!(reading.detail.contains("assumed"), "{}", reading.detail);
    }

    #[test]
    fn positions_without_a_physical_unit_are_not_placed_and_unknown_ones_refused() {
        let reading = stage_reading(&plane(4.0, Some("reference frame"))).unwrap();
        assert_eq!(
            reading.unit_issue,
            Some(StageUnitIssue::NotALength("reference frame".into()))
        );
        let mut tile = super::super::tests::tile("a.ome.tif");
        tile.stage = Some(reading);
        let placement = super::super::place_from_stage(&tile, None).unwrap();
        assert_eq!(placement.translation, None);
        assert!(
            placement.detail.contains("reference frame"),
            "{}",
            placement.detail
        );

        let reading = stage_reading(&plane(4.0, Some("furlong"))).unwrap();
        assert_eq!(
            reading.unit_issue,
            Some(StageUnitIssue::Unknown("furlong".into()))
        );
        tile.stage = Some(reading);
        let error = super::super::place_from_stage(&tile, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown unit `furlong`"), "{error}");

        // a millimetre reading lands in the tile's micrometres
        tile.stage = stage_reading(&plane(1.5, Some("mm")));
        let placement = super::super::place_from_stage(&tile, None).unwrap();
        assert_eq!(placement.translation, Some([0.0, 3000.0, 1500.0]));
    }
}
