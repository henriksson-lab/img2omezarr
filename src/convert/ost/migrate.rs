//! Metadata-only migration of img2omezarr OST recordings from NGFF 0.5 to 0.6.
//!
//! Acquired array metadata and chunk assets are treated as immutable. Original
//! group metadata is copied to `.ngff06-backup/` before publication, and a
//! chunk manifest is compared before and after the transaction.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bioformats_rs::PixelType;
use rayon::prelude::*;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zarrs::array::Array as ZarrArray;
use zarrs::filesystem::FilesystemStore;

use crate::convert::config::{CompressionCodec, ConversionSettings, NgffVersion};
use crate::convert::writer::{create_array, write_group};

#[derive(Debug, Serialize)]
pub struct MigrationReport {
    pub root: String,
    pub dry_run: bool,
    pub already_migrated: bool,
    pub images: Vec<String>,
    pub acquired_assets: usize,
    pub acquired_bytes: u64,
    pub manifest_sha256: String,
    pub manifest_verified: bool,
    pub backup: String,
}

struct ImagePlan {
    path: String,
    metadata: Value,
    times: Vec<f64>,
    acquired: bool,
}

struct LabelPlan {
    path: String,
    metadata: Value,
    times: Vec<f64>,
}

struct LabelRegistryPlan {
    path: String,
    metadata: Value,
}

pub fn migrate_recording(root: &Path, dry_run: bool) -> anyhow::Result<MigrationReport> {
    let marker = root.join(".ngff06-migration.json");
    let root_metadata = read_json(&root.join("zarr.json"))?;
    if root_metadata
        .pointer("/attributes/ome/version")
        .and_then(Value::as_str)
        == Some("0.6")
    {
        anyhow::ensure!(
            marker.is_file(),
            "{} says 0.6 but has no completed migration marker",
            root.display()
        );
        let manifest = if dry_run {
            Manifest::empty()
        } else {
            acquired_manifest(root, &acquired_image_paths(&root_metadata)?)?
        };
        return Ok(report(
            root,
            dry_run,
            true,
            &manifest,
            image_paths(&root_metadata)?,
        ));
    }
    anyhow::ensure!(
        root_metadata
            .pointer("/attributes/ome/version")
            .and_then(Value::as_str)
            == Some("0.5"),
        "{} is not an img2omezarr OME-Zarr 0.5 recording",
        root.display()
    );
    let images = root_metadata
        .pointer("/attributes/img2omezarr/ost/images")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("recording has no img2omezarr OST image inventory"))?;
    let mut plans = Vec::new();
    for image in images {
        let path = image
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("OST image has no path"))?;
        let acquired = !image
            .get("derived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let old = read_json(&root.join(path).join("zarr.json"))?;
        plans.push(plan_image(path, old, acquired)?);
    }
    let mut label_plans = Vec::new();
    let mut label_registries = Vec::new();
    for image in &plans {
        let (registry, mut labels) = plan_labels(root, image)?;
        if let Some(registry) = registry {
            label_registries.push(registry);
        }
        label_plans.append(&mut labels);
    }
    let paths = plans
        .iter()
        .map(|plan| plan.path.clone())
        .collect::<Vec<_>>();
    let acquired_paths = plans
        .iter()
        .filter(|plan| plan.acquired)
        .map(|plan| plan.path.clone())
        .collect::<Vec<_>>();
    let backup = root.join(".ngff06-backup");
    if dry_run {
        return Ok(report(root, true, false, &Manifest::empty(), paths));
    }
    let before = acquired_manifest(root, &acquired_paths)?;
    let result = report(root, false, false, &before, paths.clone());
    anyhow::ensure!(
        !backup.exists(),
        "{} exists; restore or remove it deliberately before retrying",
        backup.display()
    );
    anyhow::ensure!(!marker.exists(), "migration marker already exists");
    fs::create_dir(&backup)?;
    backup_metadata(root, &backup, &paths, &label_plans, &label_registries)?;

    let store = Arc::new(FilesystemStore::new(root)?);
    let mut settings = ConversionSettings::default();
    settings.ngff_version = NgffVersion::V06;
    settings.compression.codec = CompressionCodec::None;
    for plan in &plans {
        anyhow::ensure!(
            !root
                .join(&plan.path)
                .join("coordinateTransformations/time")
                .exists(),
            "{} already has a time coordinate field",
            plan.path
        );
        write_time_field(&store, &plan.path, &plan.times, &settings)?;
        atomic_json(&root.join(&plan.path).join("zarr.json"), &plan.metadata)?;
    }
    for plan in &label_plans {
        anyhow::ensure!(
            !root
                .join(&plan.path)
                .join("coordinateTransformations/time")
                .exists(),
            "{} already has a time coordinate field",
            plan.path
        );
        write_time_field(&store, &plan.path, &plan.times, &settings)?;
        atomic_json(&root.join(&plan.path).join("zarr.json"), &plan.metadata)?;
    }
    for registry in &label_registries {
        atomic_json(
            &root.join(&registry.path).join("zarr.json"),
            &registry.metadata,
        )?;
    }
    let mut migrated_root = root_metadata;
    let attrs = migrated_root
        .get_mut("attributes")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow::anyhow!("root has no attributes"))?;
    let transforms = plans
        .iter()
        .filter(|plan| plan.acquired)
        .map(|plan| {
            json!({
                "type":"identity",
                "input":{"path":plan.path, "name":"physical"},
                "output":{"name":"recording"}
            })
        })
        .collect::<Vec<_>>();
    attrs["ome"] = json!({
        "version":"0.6",
        "scene":{
            "coordinateSystems":[{"name":"recording", "axes":scene_axes()}],
            "coordinateTransformations":transforms
        }
    });
    atomic_json(&root.join("zarr.json"), &migrated_root)?;
    let after = acquired_manifest(root, &acquired_paths)?;
    anyhow::ensure!(
        before == after,
        "acquired pixel asset manifest changed during metadata migration"
    );
    atomic_json(
        &marker,
        &json!({
            "format":"img2omezarr-ost-ngff06-migration-v1",
            "manifest_sha256":hex(&before.digest),
            "acquired_assets":before.files,
            "acquired_bytes":before.bytes,
            "backup":".ngff06-backup"
        }),
    )?;
    Ok(result)
}

fn plan_image(path: &str, mut document: Value, acquired: bool) -> anyhow::Result<ImagePlan> {
    let frames = document
        .pointer("/attributes/img2omezarr/ost/frames/frame")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("{path} has no exact OST frame table"))?
        .iter()
        .map(|value| {
            value
                .as_f64()
                .ok_or_else(|| anyhow::anyhow!("{path} has a nonnumeric frame id"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    anyhow::ensure!(!frames.is_empty(), "{path} has no acquired stacks");
    let ost = document
        .pointer("/attributes/img2omezarr/ost")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("{path} has no OST provenance"))?;
    let spacing = ["x", "y", "z"].map(|name| {
        ost.pointer(&format!("/resolution_um/{name}"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0)
    });
    let source = ost
        .pointer("/displacement_um/source")
        .and_then(Value::as_str)
        .unwrap_or("");
    let old_sign = if source.starts_with("-(") { -1.0 } else { 1.0 };
    let displacement = ["x", "y", "z"].map(|name| {
        old_sign
            * ost
                .pointer(&format!("/displacement_um/{name}"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
    });

    let attrs = document
        .pointer_mut("/attributes")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow::anyhow!("{path} has no attributes"))?;
    let ome = attrs
        .get_mut("ome")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow::anyhow!("{path} has no OME metadata"))?;
    let multiscale = ome
        .get_mut("multiscales")
        .and_then(Value::as_array_mut)
        .and_then(|values| values.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow::anyhow!("{path} has no multiscale"))?;
    let axes = multiscale
        .remove("axes")
        .ok_or_else(|| anyhow::anyhow!("{path} has no legacy axes"))?;
    let axis_values = axes
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("{path} axes are not an array"))?;
    let rank = axis_values.len();
    let axis = |name: &str| {
        axis_values
            .iter()
            .position(|axis| axis.get("name").and_then(Value::as_str) == Some(name))
            .ok_or_else(|| anyhow::anyhow!("{path} lacks {name} axis"))
    };
    let (t, z, y, x) = (axis("t")?, axis("z")?, axis("y")?, axis("x")?);
    let average = multiscale
        .get("metadata")
        .and_then(|value| value.get("method"))
        .and_then(Value::as_str)
        .is_some_and(|method| method.contains("average"));
    let datasets = multiscale
        .get_mut("datasets")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("{path} has no datasets"))?;
    for dataset in datasets {
        let dataset_path = dataset
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("{path} level has no path"))?
            .to_owned();
        let transforms = dataset
            .get("coordinateTransformations")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("{path}/{dataset_path} has no transforms"))?;
        let mut scale = transforms
            .iter()
            .find(|row| row.get("type").and_then(Value::as_str) == Some("scale"))
            .and_then(|row| row.get("scale"))
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{path}/{dataset_path} has no scale"))?;
        anyhow::ensure!(
            scale.len() == rank,
            "{path}/{dataset_path} scale rank mismatch"
        );
        scale[t] = json!(1.0);
        let mut translation = vec![json!(0.0); scale.len()];
        let spatial = [(x, 0usize), (y, 1usize), (z, 2usize)];
        for (index, xyz) in spatial {
            let level_pitch = scale[index].as_f64().unwrap_or(spacing[xyz]);
            let centre = if xyz < 2 {
                spacing[xyz] / 2.0
                    + if average {
                        (level_pitch - spacing[xyz]) / 2.0
                    } else {
                        0.0
                    }
            } else if average {
                (level_pitch - spacing[xyz]) / 2.0
            } else {
                0.0
            };
            translation[index] = json!(displacement[xyz] + centre);
        }
        dataset["coordinateTransformations"] = json!([{
            "type":"sequence", "input":{"path":dataset_path}, "output":{"name":"native"},
            "transformations":[{"type":"scale","scale":scale},{"type":"translation","translation":translation}]
        }]);
    }
    multiscale.insert(
        "coordinateSystems".into(),
        json!([
            {"name":"physical", "axes":axes.clone()},
            {"name":"native", "axes":axes}
        ]),
    );
    multiscale.insert("coordinateTransformations".into(), json!([{
        "type":"byDimension", "input":{"name":"native"}, "output":{"name":"physical"},
        "transformations":[
            {"transformation":{"type":"coordinates","path":"coordinateTransformations/time"},"inputAxes":[t],"outputAxes":[t]},
            {"transformation":{"type":"identity"},"inputAxes": (0..rank).filter(|index| *index != t).collect::<Vec<_>>(),"outputAxes": (0..rank).filter(|index| *index != t).collect::<Vec<_>>()}
        ]
    }]));
    ome.insert("version".into(), json!("0.6"));
    let _ = ome;
    let _ = attrs;
    if let Some(time) = document.pointer_mut("/attributes/img2omezarr/ost/time") {
        time["scale_is_median_frame_step"] = json!(false);
        time["exact_coordinate_array"] = json!("coordinateTransformations/time");
    }
    Ok(ImagePlan {
        path: path.into(),
        metadata: document,
        times: frames,
        acquired,
    })
}

fn plan_labels(
    root: &Path,
    image: &ImagePlan,
) -> anyhow::Result<(Option<LabelRegistryPlan>, Vec<LabelPlan>)> {
    let registry_path = format!("{}/labels", image.path);
    let file = root.join(&registry_path).join("zarr.json");
    if !file.is_file() {
        return Ok((None, Vec::new()));
    }
    let mut registry = read_json(&file)?;
    let names = registry
        .pointer("/attributes/ome/labels")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("{registry_path} has no OME label registry"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("{registry_path} contains a non-string label"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    registry["attributes"]["ome"]["version"] = json!("0.6");
    let mut plans = Vec::new();
    for name in names {
        let path = format!("{registry_path}/{name}");
        let metadata = read_json(&root.join(&path).join("zarr.json"))?;
        plans.push(plan_label(&path, metadata, &image.metadata, &image.times)?);
    }
    Ok((
        Some(LabelRegistryPlan {
            path: registry_path,
            metadata: registry,
        }),
        plans,
    ))
}

fn plan_label(
    path: &str,
    mut document: Value,
    source: &Value,
    times: &[f64],
) -> anyhow::Result<LabelPlan> {
    let source_multiscale = source
        .pointer("/attributes/ome/multiscales/0")
        .ok_or_else(|| anyhow::anyhow!("source image for {path} has no multiscale"))?;
    let source_axes = source_multiscale
        .pointer("/coordinateSystems/0/axes")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("source image for {path} has no 0.6 axes"))?;
    let channel = source_axes
        .iter()
        .position(|axis| axis.get("name").and_then(Value::as_str) == Some("c"))
        .ok_or_else(|| anyhow::anyhow!("source image for {path} has no channel axis"))?;
    let axes = source_axes
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != channel)
        .map(|(_, axis)| axis.clone())
        .collect::<Vec<_>>();
    let source_datasets = source_multiscale
        .get("datasets")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("source image for {path} has no datasets"))?;
    let label_multiscale = document
        .pointer_mut("/attributes/ome/multiscales/0")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow::anyhow!("{path} has no label multiscale"))?;
    let datasets = label_multiscale
        .get_mut("datasets")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("{path} has no label datasets"))?;
    for dataset in datasets {
        let level = dataset
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("{path} has a level without a path"))?;
        let source_dataset = source_datasets
            .iter()
            .find(|candidate| candidate.get("path").and_then(Value::as_str) == Some(level))
            .ok_or_else(|| anyhow::anyhow!("{path}/{level} has no corresponding source level"))?;
        let transforms = source_dataset
            .pointer("/coordinateTransformations/0/transformations")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("source level {level} has no regular sequence"))?
            .iter()
            .cloned()
            .map(|mut transform| {
                for key in ["scale", "translation"] {
                    if let Some(values) = transform.get_mut(key).and_then(Value::as_array_mut) {
                        anyhow::ensure!(
                            values.len() == source_axes.len(),
                            "source {key} rank mismatch"
                        );
                        values.remove(channel);
                    }
                }
                Ok(transform)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        dataset["coordinateTransformations"] = json!([{
            "type":"sequence", "input":{"path":level}, "output":{"name":"native"},
            "transformations":transforms
        }]);
    }
    label_multiscale.remove("axes");
    label_multiscale.insert(
        "coordinateSystems".into(),
        json!([{"name":"physical","axes":axes.clone()},{"name":"native","axes":axes}]),
    );
    let rank = source_axes.len() - 1;
    label_multiscale.insert(
        "coordinateTransformations".into(),
        json!([{
            "type":"byDimension", "input":{"name":"native"}, "output":{"name":"physical"},
            "transformations":[
                {"transformation":{"type":"coordinates","path":"coordinateTransformations/time"},"inputAxes":[0],"outputAxes":[0]},
                {"transformation":{"type":"identity"},"inputAxes":(1..rank).collect::<Vec<_>>(),"outputAxes":(1..rank).collect::<Vec<_>>()}
            ]
        }]),
    );
    document["attributes"]["ome"]["version"] = json!("0.6");
    document["attributes"]["image-label"]["version"] = json!("0.6");
    Ok(LabelPlan {
        path: path.into(),
        metadata: document,
        times: times.to_vec(),
    })
}

fn write_time_field(
    store: &Arc<FilesystemStore>,
    path: &str,
    times: &[f64],
    settings: &ConversionSettings,
) -> anyhow::Result<()> {
    let group = format!("{path}/coordinateTransformations/time");
    create_array(
        store,
        &format!("/{group}/0"),
        &[times.len(), 1],
        &[times.len(), 1],
        &["t".into(), "coordinate".into()],
        PixelType::Float64,
        true,
        settings,
    )?;
    ZarrArray::open(store.clone(), &format!("/{group}/0"))?.store_chunk(&[0, 0], times)?;
    write_group(
        store,
        &format!("/{group}"),
        json!({"ome":{
            "version":"0.6","multiscales":[{
                "name":"exact acquired stack times",
                "coordinateSystems":[{"name":"time_coordinates","axes":[
                    {"name":"t","type":"time","unit":"second","discrete":false},
                    {"name":"coordinate","type":"coordinate","discrete":true}
                ]}],
                "datasets":[{"path":"0","coordinateTransformations":[{"type":"scale","scale":[1.0],"input":{"path":"0"},"output":{"name":"time_coordinates"}}]}]
            }]
        }}),
        NgffVersion::V06,
    )
}

#[derive(PartialEq)]
struct Manifest {
    files: usize,
    bytes: u64,
    digest: [u8; 32],
}
impl Manifest {
    fn empty() -> Self {
        Self {
            files: 0,
            bytes: 0,
            digest: [0; 32],
        }
    }
}
fn acquired_manifest(root: &Path, paths: &[String]) -> anyhow::Result<Manifest> {
    let mut assets = Vec::new();
    for path in paths {
        let metadata = read_json(&root.join(path).join("zarr.json"))?;
        let datasets = metadata
            .pointer("/attributes/ome/multiscales/0/datasets")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("{path} has no datasets"))?;
        for dataset in datasets {
            let level = dataset
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("{path} level has no path"))?;
            collect_dataset_assets(&root.join(path).join(level), root, &mut assets)?;
        }
    }
    assets.sort_by(|left, right| left.0.cmp(&right.0));
    let rows = assets
        .par_iter()
        .map(
            |(path, file_path)| -> anyhow::Result<(String, u64, [u8; 32])> {
                let length = fs::metadata(file_path)?.len();
                let mut file = fs::File::open(file_path)?;
                let mut file_hash = Sha256::new();
                let mut buffer = vec![0u8; 1024 * 1024];
                loop {
                    let count = file.read(&mut buffer)?;
                    if count == 0 {
                        break;
                    }
                    file_hash.update(&buffer[..count]);
                }
                Ok((path.clone(), length, file_hash.finalize().into()))
            },
        )
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut hash = Sha256::new();
    let mut bytes = 0;
    for (path, length, file_digest) in rows {
        hash.update(path.as_bytes());
        hash.update(length.to_le_bytes());
        hash.update(file_digest);
        bytes += length;
    }
    Ok(Manifest {
        files: assets.len(),
        bytes,
        digest: hash.finalize().into(),
    })
}
fn collect_dataset_assets(
    dir: &Path,
    base: &Path,
    assets: &mut Vec<(String, PathBuf)>,
) -> anyhow::Result<()> {
    let chunk_root = dir.join("c");
    if !chunk_root.is_dir() {
        return collect_assets(dir, base, assets);
    }
    let branches = fs::read_dir(&chunk_root)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    let groups = branches
        .par_iter()
        .map(|branch| {
            let mut local = Vec::new();
            if branch.is_dir() {
                collect_assets(branch, base, &mut local)?;
            } else {
                local.push((
                    branch.strip_prefix(base)?.to_string_lossy().into_owned(),
                    branch.clone(),
                ));
            }
            Ok(local)
        })
        .collect::<anyhow::Result<Vec<Vec<(String, PathBuf)>>>>()?;
    assets.extend(groups.into_iter().flatten());
    Ok(())
}
fn collect_assets(
    dir: &Path,
    base: &Path,
    assets: &mut Vec<(String, PathBuf)>,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_assets(&path, base, assets)?;
        } else if entry.file_name() != "zarr.json"
            && entry.file_name() != ".zarray"
            && entry.file_name() != ".zattrs"
        {
            assets.push((
                path.strip_prefix(base)?.to_string_lossy().into_owned(),
                path,
            ));
        }
    }
    Ok(())
}
fn backup_metadata(
    root: &Path,
    backup: &Path,
    paths: &[String],
    labels: &[LabelPlan],
    registries: &[LabelRegistryPlan],
) -> anyhow::Result<()> {
    fs::copy(root.join("zarr.json"), backup.join("zarr.json"))?;
    for path in paths
        .iter()
        .map(String::as_str)
        .chain(labels.iter().map(|plan| plan.path.as_str()))
        .chain(registries.iter().map(|plan| plan.path.as_str()))
    {
        let out = backup.join(path);
        fs::create_dir_all(&out)?;
        fs::copy(root.join(path).join("zarr.json"), out.join("zarr.json"))?;
    }
    Ok(())
}
fn atomic_json(path: &Path, value: &Value) -> anyhow::Result<()> {
    let tmp = path.with_file_name(".ngff06-new-zarr.json");
    anyhow::ensure!(
        !tmp.exists(),
        "stale migration temporary file {}",
        tmp.display()
    );
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}
fn read_json(path: &Path) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn image_paths(root: &Value) -> anyhow::Result<Vec<String>> {
    Ok(root
        .pointer("/attributes/img2omezarr/ost/images")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("no OST images"))?
        .iter()
        .filter_map(|v| v.get("path").and_then(Value::as_str).map(str::to_owned))
        .collect())
}
fn acquired_image_paths(root: &Value) -> anyhow::Result<Vec<String>> {
    Ok(root
        .pointer("/attributes/img2omezarr/ost/images")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("no OST images"))?
        .iter()
        .filter(|value| {
            !value
                .get("derived")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .filter_map(|value| value.get("path").and_then(Value::as_str).map(str::to_owned))
        .collect())
}
fn scene_axes() -> Value {
    json!([{"name":"t","type":"time","unit":"second","discrete":false},{"name":"c","type":"channel","discrete":true},{"name":"z","type":"space","unit":"micrometer","discrete":false},{"name":"y","type":"space","unit":"micrometer","discrete":false},{"name":"x","type":"space","unit":"micrometer","discrete":false}])
}
fn report(
    root: &Path,
    dry_run: bool,
    already_migrated: bool,
    manifest: &Manifest,
    images: Vec<String>,
) -> MigrationReport {
    MigrationReport {
        root: root.display().to_string(),
        dry_run,
        already_migrated,
        images,
        acquired_assets: manifest.files,
        acquired_bytes: manifest.bytes,
        manifest_sha256: hex(&manifest.digest),
        manifest_verified: !dry_run,
        backup: ".ngff06-backup".into(),
    }
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
