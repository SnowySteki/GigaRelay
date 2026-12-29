use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use anyhow::{Context, Result, ensure};
use zip::ZipArchive;

use super::{MAX_ENTRIES, MAX_PATH_BYTES, Progress, check_folder_count, check_zip_size};

// A tiny compressed ZIP can still contain a very large directory. Limit what
// the ZIP parser can read before it hands us the list. No files are extracted.
struct IndexReader<'a> {
    file: &'a File,
    remaining: usize,
    progress: &'a Progress,
}

impl Read for IndexReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.progress.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::other("Cancelled"));
        }
        if self.remaining == 0 {
            return Err(io::Error::other("The ZIP directory is too large."));
        }
        let limit = buf.len().min(self.remaining);
        let count = self.file.read(&mut buf[..limit])?;
        self.remaining -= count;
        Ok(count)
    }
}

impl Seek for IndexReader<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

pub fn open_existing(path: &Path, progress: &Progress) -> Result<(File, Vec<PathBuf>)> {
    progress.check()?;
    let file = super::lock_read_only(path)?;
    check_zip_size(file.metadata()?.len())?;
    let reader = IndexReader {
        file: &file,
        remaining: 64 * 1024 * 1024,
        progress,
    };
    let zip = ZipArchive::new(BufReader::new(reader))
        .context("Cannot read the ZIP directory. Check that the archive is complete.")?;
    ensure!(
        zip.len() <= MAX_ENTRIES,
        "The ZIP contains too many entries."
    );
    let mut roots = BTreeSet::new();
    let mut bytes = 0;
    for entry in zip.file_names() {
        progress.check()?;
        bytes += entry.len();
        ensure!(
            bytes <= MAX_PATH_BYTES,
            "The ZIP contains too much filename data."
        );
        if let Some(root) = top_folder(entry)? {
            roots.insert(PathBuf::from(root));
            check_folder_count(roots.len())?;
        }
    }
    Ok((file, roots.into_iter().collect()))
}

// Some tools omit directory entries. Both "A/" and "A/B/file" imply A.
// A file stored directly at the root contributes no clipboard line.
fn top_folder(entry: &str) -> Result<Option<&str>> {
    let mut path = entry;
    while let Some(rest) = path.strip_prefix("./").or_else(|| path.strip_prefix(".\\")) {
        path = rest;
    }
    ensure!(
        !path.starts_with(['/', '\\'])
            && !path.contains(':')
            && !path.chars().any(char::is_control)
            && !path.split(['/', '\\']).any(|part| part == ".."),
        "The ZIP contains an unsafe path."
    );
    let Some((root, _)) = path.split_once(['/', '\\']) else {
        return Ok(None);
    };
    ensure!(
        !root.trim().is_empty() && root.encode_utf16().count() <= 255,
        "The ZIP contains an invalid top-level folder name."
    );
    Ok(Some(root))
}
