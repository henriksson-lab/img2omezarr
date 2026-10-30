#![cfg(feature = "core-bioformats")]

use bioformats_rs::tiff::{PyramidOmeTiffWriter, TiffWriter};
use bioformats_rs::{FormatWriter, ImageMetadata, PixelType};
use img2omezarr::convert::{
    config::{ConversionSettings, ConvertJob, OutputTarget, ResolutionPolicy},
    convert_many,
    progress::{NoProgress, ProgressSink},
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use zarrs::{
    array::{Array, ArraySubset},
    filesystem::FilesystemStore,
};

fn settings(workers: usize) -> ConversionSettings {
    let mut s = ConversionSettings::default();
    s.max_workers = workers;
    s.tile_width = 7;
    s.tile_height = 5;
    s.chunk_depth = 2;
    s.resolution_policy = ResolutionPolicy::TargetMinSize(4);
    s.positions.disabled = true;
    s
}

fn convert(input: &Path, output: &Path, workers: usize) {
    convert_many(
        vec![ConvertJob {
            input: input.into(),
            output: OutputTarget::Local(output.into()),
        }],
        settings(workers),
        NoProgress,
    )
    .unwrap();
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, directory: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).unwrap().into(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

fn identical_outputs(a: &Path, b: &Path) {
    let (a, b) = (files(a), files(b));
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
    for (path, bytes) in a {
        assert!(bytes == b[&path], "different output {}", path.display());
    }
}

#[test]
fn single_stateful_volume_is_identical_with_serial_and_parallel_chunks() {
    let d = tempfile::tempdir().unwrap();
    let input = d.path().join("volume.ome.tif");
    let meta = ImageMetadata {
        size_x: 47,
        size_y: 35,
        size_z: 3,
        size_c: 2,
        size_t: 3,
        image_count: 18,
        pixel_type: PixelType::Uint16,
        ..Default::default()
    };
    let mut writer = TiffWriter::new().with_auto_ome_xml();
    writer.set_metadata(&meta).unwrap();
    writer.set_id(&input).unwrap();
    for p in 0..18u16 {
        let pixels = (0..47 * 35u16).map(|i| p * 2000 + i).collect::<Vec<_>>();
        let bytes = pixels
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>();
        writer.save_bytes(p as u32, &bytes).unwrap();
    }
    writer.close().unwrap();
    let (serial, parallel) = (d.path().join("serial.zarr"), d.path().join("parallel.zarr"));
    convert(&input, &serial, 1);
    convert(&input, &parallel, 4);
    identical_outputs(&serial, &parallel);
    let array = Array::open(Arc::new(FilesystemStore::new(&parallel).unwrap()), "/0").unwrap();
    let subset = ArraySubset::new_with_start_shape(vec![0; 5], vec![3, 2, 3, 35, 47]).unwrap();
    // The TIFF is XYCZT (C before Z); the exported array is TCZYX.
    let expected = (0..3u16)
        .flat_map(|t| {
            (0..2u16).flat_map(move |c| {
                (0..3u16)
                    .flat_map(move |z| (0..47 * 35u16).map(move |i| (t * 6 + z * 2 + c) * 2000 + i))
            })
        })
        .collect::<Vec<_>>();
    let actual = array.retrieve_array_subset::<Vec<u16>>(&subset).unwrap();
    assert_eq!(actual.len(), expected.len());
    assert!(
        actual == expected,
        "incorrect TCZYX pixels at {:?}",
        actual.iter().zip(&expected).position(|(a, b)| a != b)
    );
}

#[test]
fn packed_rgb_and_generated_levels_are_identical_with_parallel_workers() {
    let d = tempfile::tempdir().unwrap();
    let input = d.path().join("rgb.ome.tif");
    let meta = ImageMetadata {
        size_x: 17,
        size_y: 13,
        size_c: 3,
        size_t: 2,
        image_count: 2,
        is_rgb: true,
        is_interleaved: true,
        ..Default::default()
    };
    let mut writer = TiffWriter::new().with_auto_ome_xml();
    writer.set_metadata(&meta).unwrap();
    writer.set_id(&input).unwrap();
    for t in 0..2u8 {
        let data = (0..17 * 13)
            .flat_map(|i| {
                [
                    i as u8,
                    (i as u8).wrapping_add(40 + t),
                    (i as u8).wrapping_add(80 + t),
                ]
            })
            .collect::<Vec<_>>();
        writer.save_bytes(t as u32, &data).unwrap();
    }
    writer.close().unwrap();
    let (a, b) = (d.path().join("a.zarr"), d.path().join("b.zarr"));
    convert(&input, &a, 1);
    convert(&input, &b, 4);
    identical_outputs(&a, &b);
}

#[test]
fn source_pyramids_are_identical_with_parallel_workers() {
    let d = tempfile::tempdir().unwrap();
    let input = d.path().join("pyramid.ome.tif");
    let meta = ImageMetadata {
        size_x: 16,
        size_y: 16,
        ..Default::default()
    };
    let mut writer = PyramidOmeTiffWriter::new();
    writer.set_metadata(&meta).unwrap();
    writer.set_id(&input).unwrap();
    writer
        .save_bytes(0, &(0..256).map(|v| v as u8).collect::<Vec<_>>())
        .unwrap();
    writer.add_resolution_level(vec![vec![231; 64]]);
    writer.close().unwrap();
    let (a, b) = (d.path().join("a.zarr"), d.path().join("b.zarr"));
    for (output, workers) in [(&a, 1), (&b, 4)] {
        let mut s = settings(workers);
        s.resolution_policy = ResolutionPolicy::ExistingOrTargetMinSize(4);
        convert_many(
            vec![ConvertJob {
                input: input.clone(),
                output: OutputTarget::Local(output.clone()),
            }],
            s,
            NoProgress,
        )
        .unwrap();
    }
    identical_outputs(&a, &b);
}

#[test]
fn batch_jobs_share_the_worker_budget_without_nested_pool_deadlock() {
    let d = tempfile::tempdir().unwrap();
    let mut jobs = Vec::new();
    for i in 0..3 {
        let input = d
            .path()
            .join(format!("input{i}&sizeX=17&sizeY=13&sizeT=2.fake"));
        fs::write(&input, []).unwrap();
        jobs.push(ConvertJob {
            input,
            output: OutputTarget::Local(d.path().join(format!("out{i}.zarr"))),
        });
    }
    let reports = convert_many(jobs, settings(6), NoProgress).unwrap();
    assert_eq!(reports.len(), 3);
    for report in reports {
        assert!(report.output.join("0/zarr.json").exists());
    }
}

struct BrokenChunk(PathBuf);
impl ProgressSink for BrokenChunk {
    fn series_started(&self, _: usize, _: usize, _: usize) {
        fs::create_dir_all(self.0.join("0/c/0/0/0/0/0")).unwrap();
    }
}

#[test]
fn failed_worker_write_is_reported_and_threads_are_joined() {
    let d = tempfile::tempdir().unwrap();
    let input = d.path().join("broken&sizeX=40&sizeY=30.fake");
    fs::write(&input, []).unwrap();
    let output = d.path().join("broken.zarr");
    let result = convert_many(
        vec![ConvertJob {
            input,
            output: OutputTarget::Local(output.clone()),
        }],
        settings(4),
        BrokenChunk(output),
    );
    assert!(result.is_err());
}

struct CancelAfterChunk(std::sync::atomic::AtomicBool);
impl ProgressSink for CancelAfterChunk {
    fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn chunk_finished(&self, _: usize, _: usize, _: usize, _: usize) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn cancellation_stops_the_reader_and_joins_pending_chunk_workers() {
    let d = tempfile::tempdir().unwrap();
    let input = d.path().join("cancel&sizeX=100&sizeY=80&sizeT=2.fake");
    fs::write(&input, []).unwrap();
    let result = convert_many(
        vec![ConvertJob {
            input,
            output: OutputTarget::Local(d.path().join("cancel.zarr")),
        }],
        settings(3),
        CancelAfterChunk(std::sync::atomic::AtomicBool::new(false)),
    );
    assert!(result.unwrap_err().to_string().contains("cancelled"));
}
