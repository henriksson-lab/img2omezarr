//! Read access to an OST recording, either an unpacked `<name>.ost/` directory
//! or a `<name>.ost.zip` holding one. Zip entries are read in place: recordings
//! reach tens of gigabytes, so they are never extracted.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A cheaply cloneable handle; each clone reads independently, so worker
/// threads decode slices in parallel without sharing a cursor.
#[derive(Clone)]
pub enum OstStore {
    Dir(PathBuf),
    Zip {
        archive: zip::ZipArchive<SharedFile>,
        /// The path of the `.ost` root inside the zip, ending in `/` (or empty).
        prefix: String,
    },
}

impl OstStore {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if path.is_dir() {
            if !path.join("rmd.ostxml").is_file() {
                anyhow::bail!("{} has no rmd.ostxml", path.display());
            }
            return Ok(Self::Dir(path.to_path_buf()));
        }
        let archive = zip::ZipArchive::new(SharedFile::open(path)?)
            .map_err(|err| anyhow::anyhow!("{}: {err}", path.display()))?;
        let prefix = archive_root(archive.file_names())
            .ok_or_else(|| anyhow::anyhow!("{} holds no rmd.ostxml", path.display()))?;
        Ok(Self::Zip { archive, prefix })
    }

    /// Every file, as a path relative to the `.ost` root with `/` separators.
    pub fn files(&self) -> anyhow::Result<Vec<String>> {
        match self {
            Self::Dir(root) => {
                let mut files = Vec::new();
                walk(root, "", &mut files)?;
                Ok(files)
            }
            Self::Zip { archive, prefix } => Ok(archive
                .file_names()
                .filter_map(|name| name.strip_prefix(prefix.as_str()))
                .filter(|name| !name.is_empty() && !name.ends_with('/'))
                .map(str::to_owned)
                .collect()),
        }
    }

    pub fn read(&mut self, relative: &str) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Dir(root) => Ok(std::fs::read(root.join(relative))?),
            Self::Zip { archive, prefix } => {
                let name = format!("{prefix}{relative}");
                let mut entry = archive
                    .by_name(&name)
                    .map_err(|err| anyhow::anyhow!("{name}: {err}"))?;
                let mut bytes = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut bytes)?;
                Ok(bytes)
            }
        }
    }
}

/// The `.ost` root of a zip: the directory of its shallowest `rmd.ostxml`,
/// ignoring macOS resource forks.
pub(crate) fn archive_root<'a>(names: impl Iterator<Item = &'a str>) -> Option<String> {
    names
        .filter(|name| !name.starts_with("__MACOSX/"))
        .filter_map(|name| {
            if name == "rmd.ostxml" {
                Some("")
            } else {
                name.strip_suffix("/rmd.ostxml")
            }
        })
        .min_by_key(|root| (root.matches('/').count(), root.len()))
        .map(|root| {
            if root.is_empty() {
                String::new()
            } else {
                format!("{root}/")
            }
        })
}

fn walk(dir: &Path, relative: &str, files: &mut Vec<String>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        if entry.file_type()?.is_dir() {
            walk(&entry.path(), &path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// A file read with positioned reads, so clones share one descriptor but keep
/// their own position.
#[derive(Clone, Debug)]
pub struct SharedFile {
    file: Arc<File>,
    len: u64,
    position: u64,
}

impl SharedFile {
    fn open(path: &Path) -> anyhow::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file: Arc::new(file),
            len,
            position: 0,
        })
    }
}

impl Read for SharedFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = read_at(&self.file, buf, self.position)?;
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for SharedFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        self.position = target.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before start")
        })?;
        Ok(self.position)
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_root_is_the_shallowest_rmd_outside_macos_forks() {
        let names = [
            "__MACOSX/x.ost/rmd.ostxml",
            "x.ost/",
            "x.ost/blob-chDIC/00010000/b00000000.jpg",
            "x.ost/data/old.ost/rmd.ostxml",
            "x.ost/rmd.ostxml",
        ];
        assert_eq!(archive_root(names.into_iter()).as_deref(), Some("x.ost/"));
        assert_eq!(
            archive_root(["rmd.ostxml"].into_iter()).as_deref(),
            Some("")
        );
        assert_eq!(archive_root(["a.jpg"].into_iter()), None);
    }
}
