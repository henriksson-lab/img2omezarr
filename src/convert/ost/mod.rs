//! Endrov OST 3.x recordings (`<name>.ost/` or `<name>.ost.zip`).
//!
//! A recording holds one `rmd.ostxml` and, per channel, a slice directory
//! `blob-ch<ID>/<frame:8>/b<z:8>.<ext>`. Channels differ in size, binning,
//! slice count and frame sampling, so each becomes its own multiscale image;
//! see `docs/ost.md`.
use std::collections::BTreeMap;
use std::path::Path;

pub mod migrate;
pub mod rmd;
pub mod store;
mod writer;

pub use writer::{
    decode_slice, derived_reason, inspect_ost, write_ost_omezarr, write_ost_omezarr_verified,
    OstImage, Plane, METADATA_FILE,
};

use rmd::{OstChannel, OstMetadata};
use store::OstStore;

/// Whether `path` is an OST recording: an `.ost` directory (or any directory
/// holding `rmd.ostxml`), or an `.ost.zip`.
pub fn is_ost_input(path: &Path) -> bool {
    if path.is_dir() {
        return path.join("rmd.ostxml").is_file();
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ost.zip"))
}

/// The recording name: the input without `.zip` and `.ost`.
pub fn recording_name(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("recording");
    let name = name.strip_suffix(".zip").unwrap_or(name);
    name.strip_suffix(".ost").unwrap_or(name).to_owned()
}

/// What was found on disk for one channel.
#[derive(Debug, Clone)]
pub struct ChannelLayout {
    /// The output image path (the channel id, made path safe and unique).
    pub path: String,
    /// The channel's metadata, when `rmd.ostxml` describes it.
    pub channel: OstChannel,
    pub blob_dir: String,
    /// Frame ids with at least one slice, ascending: index = t.
    pub frames: Vec<i64>,
    /// Per t: slice index z -> file, relative to the `.ost` root.
    pub slices: Vec<BTreeMap<usize, String>>,
    /// One past the largest slice index of any frame.
    pub size_z: usize,
    /// Extensions of the slice files, e.g. `["jpg"]`.
    pub extensions: Vec<String>,
}

impl ChannelLayout {
    /// (t, z) of every plane absent from its frame below `size_z`.
    pub fn missing_planes(&self) -> Vec<[usize; 2]> {
        let mut missing = Vec::new();
        for (t, slices) in self.slices.iter().enumerate() {
            for z in 0..self.size_z {
                if !slices.contains_key(&z) {
                    missing.push([t, z]);
                }
            }
        }
        missing
    }
}

#[derive(Debug, Clone)]
pub struct RecordingLayout {
    pub metadata: OstMetadata,
    pub rmd: String,
    pub channels: Vec<ChannelLayout>,
    /// Inconsistencies noticed while listing (also reported as warnings).
    pub notes: Vec<String>,
}

pub fn read_layout(store: &mut OstStore) -> anyhow::Result<RecordingLayout> {
    let rmd = String::from_utf8_lossy(&store.read("rmd.ostxml")?).into_owned();
    let metadata = rmd::parse(&rmd)?;
    let files = store.files()?;
    let mut notes = Vec::new();

    // blob dir -> frame -> z -> file
    let mut blobs: BTreeMap<String, BTreeMap<i64, BTreeMap<usize, String>>> = BTreeMap::new();
    let mut caches: BTreeMap<String, String> = BTreeMap::new();
    for file in &files {
        let mut parts = file.split('/');
        let (Some(blob), Some(second)) = (parts.next(), parts.next()) else {
            continue;
        };
        if second == "imagecache.txt" && parts.next().is_none() {
            caches.insert(blob.to_owned(), file.clone());
            continue;
        }
        let (Some(slice), None) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(frame), Some(z)) = (second.parse::<i64>(), slice_index(slice)) else {
            continue;
        };
        if second.bytes().all(|byte| byte.is_ascii_digit()) {
            blobs
                .entry(blob.to_owned())
                .or_default()
                .entry(frame)
                .or_default()
                .insert(z, file.clone());
        }
    }

    let mut channels = Vec::new();
    let mut used_paths = std::collections::BTreeSet::new();
    let mut claimed = std::collections::BTreeSet::new();
    let mut described = metadata.channels.clone();
    for blob in blobs.keys() {
        let known = described
            .iter()
            .any(|channel| blob_dir_candidates(channel).contains(blob));
        if !known && blob.starts_with("blob-ch") {
            notes.push(format!(
                "{blob} has slices but no <channel> in rmd.ostxml; converted without channel metadata"
            ));
            described.push(OstChannel {
                id: blob.trim_start_matches("blob-ch").to_owned(),
                blob_id: Some(blob.clone()),
                ..Default::default()
            });
        }
    }
    for channel in described {
        let Some(blob_dir) = blob_dir_candidates(&channel)
            .into_iter()
            .find(|dir| blobs.contains_key(dir) && !claimed.contains(dir))
        else {
            notes.push(format!(
                "channel {} has no slice files ({}); skipped",
                channel.id,
                channel.blob_id.as_deref().unwrap_or("no ostblobid")
            ));
            continue;
        };
        claimed.insert(blob_dir.clone());
        let frames_found = blobs.remove(&blob_dir).unwrap_or_default();
        let frames: Vec<i64> = frames_found.keys().copied().collect();
        let slices: Vec<BTreeMap<usize, String>> = frames_found.into_values().collect();
        let size_z = slices
            .iter()
            .filter_map(|slices| slices.keys().next_back())
            .max()
            .map_or(0, |z| z + 1);
        let mut extensions = slices
            .iter()
            .flat_map(|slices| slices.values())
            .filter_map(|file| {
                file.rsplit_once('.')
                    .map(|(_, ext)| ext.to_ascii_lowercase())
            })
            .collect::<Vec<_>>();
        extensions.sort();
        extensions.dedup();

        let without_images: Vec<i64> = channel
            .frames
            .keys()
            .filter(|frame| frames.binary_search(frame).is_err())
            .copied()
            .collect();
        if !without_images.is_empty() {
            notes.push(format!(
                "channel {}: {} frame(s) in rmd.ostxml have no slices: {}",
                channel.id,
                without_images.len(),
                abbreviate(&without_images)
            ));
        }
        if channel.frames.is_empty() {
            notes.push(format!(
                "channel {}: rmd.ostxml has no <frame> entries (no per-frame timestamps or exposure times)",
                channel.id
            ));
        }
        let without_metadata: Vec<i64> = frames
            .iter()
            .filter(|frame| !channel.frames.contains_key(frame))
            .copied()
            .collect();
        if !without_metadata.is_empty() && !channel.frames.is_empty() {
            notes.push(format!(
                "channel {}: {} frame(s) have slices but no <frame> metadata: {}",
                channel.id,
                without_metadata.len(),
                abbreviate(&without_metadata)
            ));
        }
        if let Some(cache) = caches.get(&blob_dir) {
            if let Ok(text) = store.read(cache) {
                check_image_cache(
                    &channel.id,
                    &String::from_utf8_lossy(&text),
                    &frames,
                    &slices,
                    &mut notes,
                );
            }
        }

        let path = unique_path(&image_path(&channel.id), &mut used_paths);
        let layout = ChannelLayout {
            path,
            channel,
            blob_dir,
            frames,
            slices,
            size_z,
            extensions,
        };
        let missing = layout.missing_planes();
        if !missing.is_empty() {
            notes.push(format!(
                "channel {}: {} of {} planes missing (written as 0, listed in missing_planes)",
                layout.channel.id,
                missing.len(),
                layout.frames.len() * layout.size_z
            ));
        }
        channels.push(layout);
    }
    if channels.is_empty() {
        anyhow::bail!("the OST recording has no channel with slice files");
    }
    Ok(RecordingLayout {
        metadata,
        rmd,
        channels,
        notes,
    })
}

/// `b00000012.jpg` -> 12
fn slice_index(name: &str) -> Option<usize> {
    let (stem, ext) = name.rsplit_once('.')?;
    let digits = stem.strip_prefix('b')?;
    if digits.is_empty()
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || !matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "tif" | "tiff"
        )
    {
        return None;
    }
    digits.parse().ok()
}

fn blob_dir_candidates(channel: &OstChannel) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(blob) = &channel.blob_id {
        candidates.push(blob.clone());
    }
    candidates.push(format!("blob-ch{}", channel.id));
    candidates.push(format!("ch-{}", channel.id));
    candidates
}

/// A channel id as a Zarr node name.
fn image_path(id: &str) -> String {
    let path: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = path.trim_start_matches('.');
    // Reserved by the bioformats2raw layout and the metadata sidecar.
    if path.is_empty() || path == "OME" || path == "OST" {
        format!("ch_{path}")
    } else {
        path.to_owned()
    }
}

fn unique_path(path: &str, used: &mut std::collections::BTreeSet<String>) -> String {
    let mut candidate = path.to_owned();
    let mut n = 2;
    while !used.insert(candidate.clone()) {
        candidate = format!("{path}_{n}");
        n += 1;
    }
    candidate
}

/// `imagecache.txt` (`version1`, frame count, then per frame: id, slice count,
/// optional `ext.<ext>`, slice names) is Endrov's index. The files are
/// authoritative; a disagreeing index is only reported.
fn check_image_cache(
    channel: &str,
    text: &str,
    frames: &[i64],
    slices: &[BTreeMap<usize, String>],
    notes: &mut Vec<String>,
) {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    if lines.next() != Some("version1") {
        return;
    }
    let Some(count) = lines.next().and_then(|line| line.parse::<usize>().ok()) else {
        return;
    };
    let mut cached: BTreeMap<i64, usize> = BTreeMap::new();
    let mut lines = lines.peekable();
    for _ in 0..count {
        let (Some(frame), Some(n)) = (
            lines.next().and_then(|line| line.parse::<i64>().ok()),
            lines.next().and_then(|line| line.parse::<usize>().ok()),
        ) else {
            return;
        };
        if lines.peek().is_some_and(|line| line.starts_with("ext.")) {
            lines.next();
        }
        for _ in 0..n {
            lines.next();
        }
        cached.insert(frame, n);
    }
    let found: BTreeMap<i64, usize> = frames
        .iter()
        .copied()
        .zip(slices.iter().map(BTreeMap::len))
        .collect();
    if cached != found {
        let differing: Vec<i64> = cached
            .keys()
            .chain(found.keys())
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter(|frame| cached.get(frame) != found.get(frame))
            .collect();
        notes.push(format!(
            "channel {channel}: imagecache.txt disagrees with the slice files at frame(s) {}; the files are used",
            abbreviate(&differing)
        ));
    }
}

fn abbreviate(values: &[i64]) -> String {
    let shown: Vec<String> = values.iter().take(8).map(i64::to_string).collect();
    if values.len() > shown.len() {
        format!("{}, ... ({} total)", shown.join(", "), values.len())
    } else {
        shown.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_and_names_are_recognised() {
        assert!(is_ost_input(Path::new("/x/PS312_070902.ost.zip")));
        assert!(is_ost_input(Path::new("/x/A.OST.ZIP")));
        assert!(!is_ost_input(Path::new("/x/a.zip")));
        assert_eq!(
            recording_name(Path::new("/x/PS312_070902.ost.zip")),
            "PS312_070902"
        );
        assert_eq!(
            recording_name(Path::new("/x/PS312_070902.ost")),
            "PS312_070902"
        );
    }

    #[test]
    fn slice_names_and_image_paths() {
        assert_eq!(slice_index("b00000012.jpg"), Some(12));
        assert_eq!(slice_index("b00000012.PNG"), Some(12));
        assert_eq!(slice_index("thumb.jpg"), None);
        assert_eq!(slice_index("b00000012.txt"), None);
        assert_eq!(image_path("GFP"), "GFP");
        assert_eq!(image_path("a/b c"), "a_b_c");
        assert_eq!(image_path("OME"), "ch_OME");
    }

    #[test]
    fn image_cache_disagreement_is_noted() {
        let mut slices = BTreeMap::new();
        slices.insert(0, "b".to_string());
        slices.insert(1, "b".to_string());
        let cache = "version1\n2\n10040\n2\next.jpg\nb00000000\nb00000001\n10000\n2\nb00000000\nb00000001\n";
        let mut notes = Vec::new();
        check_image_cache(
            "DIC",
            cache,
            &[10000, 10040],
            &[slices.clone(), slices.clone()],
            &mut notes,
        );
        assert!(notes.is_empty(), "{notes:?}");
        let mut short = slices.clone();
        short.remove(&1);
        check_image_cache("DIC", cache, &[10000, 10040], &[slices, short], &mut notes);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("10040"), "{notes:?}");
    }
}
