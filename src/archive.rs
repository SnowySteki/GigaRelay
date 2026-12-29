use std::{
    collections::{BTreeSet, HashSet},
    fs::File,
    io::{BufWriter, Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;
use walkdir::WalkDir;
use windows::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
};
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

mod existing;
pub use existing::open_existing;

pub const MAX_FOLDERS: usize = 128;
const MAX_FILES: usize = 100_000;
const MAX_ENTRIES: usize = 200_000;
const MAX_PATH_BYTES: usize = 32 * 1024 * 1024;
const MAX_BYTES: u64 = 500_000_000_000;

pub fn check_folder_count(count: usize) -> Result<()> {
    ensure!(count <= MAX_FOLDERS, "Choose up to {MAX_FOLDERS} folders.");
    Ok(())
}

pub fn check_zip_size(bytes: u64) -> Result<()> {
    ensure!(bytes > 0, "The ZIP is empty.");
    ensure!(bytes <= MAX_BYTES, "The finished ZIP exceeds 500 GB.");
    Ok(())
}

// Windows FILE_SHARE_READ lets upload workers read the same file while
// keeping other programs from replacing or changing it during the upload.
fn open_shared_read(path: &Path) -> std::io::Result<File> {
    File::options().read(true).share_mode(1).open(path)
}

pub fn lock_read_only(path: &Path) -> Result<File> {
    open_shared_read(path)
        .context("Cannot open the ZIP. Check that it is still there and finished saving.")
}

// Bound both the data on disk and the list of paths kept in memory.
#[derive(Default)]
struct ScanBudget {
    entries: usize,
    files: usize,
    paths: usize,
    bytes: u64,
}

impl ScanBudget {
    fn visit(&mut self) -> Result<()> {
        ensure!(
            self.entries < MAX_ENTRIES,
            "Too many files and folders to scan. Split them into smaller groups."
        );
        self.entries += 1;
        Ok(())
    }

    fn file(&mut self, path: &Path, size: u64) -> Result<()> {
        ensure!(self.files < MAX_FILES, "Choose up to 100,000 files.");
        ensure!(
            path.as_os_str().len() <= MAX_PATH_BYTES - self.paths,
            "The combined file paths are too long. Try fewer folders."
        );
        ensure!(
            size <= MAX_BYTES - self.bytes,
            "The source files exceed 500 GB. Try fewer folders."
        );
        self.files += 1;
        self.paths += path.as_os_str().len();
        self.bytes += size;
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub enum Phase {
    #[default]
    Scanning,
    ReadingZip,
    Compressing(usize, usize),
    Connecting,
    Uploading(u64),
    Verifying,
}

#[derive(Default)]
pub struct Progress {
    pub phase: Mutex<Phase>,
    pub bytes: AtomicU64,
    pub cancelled: AtomicBool,
}

impl Progress {
    pub fn check(&self) -> Result<()> {
        ensure!(!self.cancelled.load(Ordering::Relaxed), "Cancelled");
        Ok(())
    }

    pub fn set(&self, phase: Phase) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = phase;
    }

    pub fn saved(&self) -> bool {
        matches!(
            *self.phase.lock().unwrap_or_else(|e| e.into_inner()),
            Phase::Connecting | Phase::Uploading(_) | Phase::Verifying
        )
    }
}

pub fn zip_name(input: &str) -> Result<String> {
    let name = input.trim();
    let base = if name.to_ascii_lowercase().ends_with(".zip") {
        &name[..name.len() - 4]
    } else {
        name
    };
    ensure!(
        !base.is_empty() && !base.ends_with(['.', ' ']),
        "Enter a ZIP name without trailing spaces or periods."
    );
    ensure!(
        base.encode_utf16().count() <= 251,
        "Choose a shorter ZIP name."
    );
    ensure!(
        !base
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c)),
        "Enter a filename only. Choose the location under Save ZIP to."
    );
    let first = base
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        first.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        first
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.chars().count() == 1 && "123456789¹²³".contains(suffix))
    });
    ensure!(
        !reserved,
        "That name is reserved by Windows. Choose another ZIP name."
    );
    Ok(format!("{base}.zip"))
}

pub fn same_folder_path(a: &Path, b: &Path) -> bool {
    let left: Vec<_> = a
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let right: Vec<_> = b
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    left == right
}

pub fn validate_folders(folders: &[PathBuf]) -> Result<()> {
    check_folder_count(folders.len())?;
    ensure!(!folders.is_empty(), "Choose at least one folder.");
    let mut seen_names = HashSet::new();
    for path in folders {
        let meta = std::fs::symlink_metadata(path).with_context(|| {
            format!(
                "Choose folders or drop one ZIP on its own. Cannot add {}.",
                path.display()
            )
        })?;
        ensure!(
            !meta.file_type().is_symlink(),
            "Folder shortcuts and links cannot be uploaded directly. Choose the real folder instead: {}",
            path.display()
        );
        ensure!(
            meta.file_type().is_dir() && path.file_name().is_some(),
            "Choose folders or drop one ZIP on its own. Cannot add {}.",
            path.display()
        );
        let name = path.file_name().unwrap().to_string_lossy();
        let key = name.to_lowercase();
        ensure!(
            seen_names.insert(key),
            "A folder named \"{name}\" is already selected. Rename one or upload them separately."
        );
    }
    Ok(())
}

// Convert Windows file timestamps to local time because classic ZIP headers
// store naive local dates rather than UTC.
fn local_zip_time(meta: &std::fs::Metadata) -> Option<DateTime> {
    let ticks = meta.last_write_time();
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        FileTimeToSystemTime(&file_time, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    DateTime::from_date_and_time(
        local.wYear,
        local.wMonth as u8,
        local.wDay as u8,
        local.wHour as u8,
        local.wMinute as u8,
        local.wSecond as u8,
    )
    .ok()
}

pub fn clipboard_text(link: &str, folders: &[PathBuf]) -> String {
    let names: BTreeSet<_> = folders
        .iter()
        .filter_map(|p| p.file_name())
        .map(|n| n.to_string_lossy())
        .collect();
    let mut text = link.to_owned();
    for name in names {
        text.push('\n');
        text.push_str(&name);
    }
    text
}

// Keep the old ZIP in place during scanning and compression. If it disappeared
// while the dialog was open, the confirmation no longer applies to this name.
fn prepare_replacement(dest: &Path) -> Result<Option<File>> {
    match open_shared_read(dest) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Cannot lock {}", dest.display())),
    }
}

fn save_zip(temp: NamedTempFile, dest: &Path, original: Option<File>) -> Result<()> {
    if let Some(file) = original {
        // Windows requires the read lock to be released just before replacement.
        drop(file);
        temp.persist(dest)
    } else {
        // Never overwrite a file that appeared while we were creating the ZIP.
        temp.persist_noclobber(dest)
    }
    .with_context(|| format!("Cannot save {}", dest.display()))?;
    Ok(())
}

// Scan before creating the temporary file so a ZIP saved inside a source
// directory cannot include itself. Ignore links to avoid traversing other trees.
pub fn create(folders: &[PathBuf], dest: &Path, replace: bool, progress: &Progress) -> Result<()> {
    validate_folders(folders)?;
    let dest_name = dest.file_name().context("Missing ZIP name")?;
    let original = if replace {
        prepare_replacement(dest)?
    } else {
        None
    };
    let previous = original.as_ref().map(|_| dest.canonicalize()).transpose()?;
    let mut files = Vec::new();
    let mut budget = ScanBudget::default();
    for folder in folders {
        let parent = folder
            .parent()
            .context("Select a folder below the drive root.")?;
        for entry in WalkDir::new(folder).follow_links(false) {
            progress.check()?;
            budget.visit()?;
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if let Some(old) = &previous
                && path
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(dest_name))
                && path.canonicalize()? == *old
            {
                continue;
            }
            let size = entry.metadata()?.len();
            budget.file(path, size)?;
            files.push((entry.into_path(), parent, size));
        }
    }

    progress.check()?;
    let mut temp = NamedTempFile::new_in(dest.parent().context("Choose a ZIP destination.")?)
        .with_context(|| format!("Cannot write to {}", dest.display()))?;
    let mut zip = ZipWriter::new(BufWriter::new(temp.as_file_mut()));
    let total = files.len();
    progress.set(Phase::Compressing(0, total));
    let mut buf = vec![0; 256 * 1024];
    for (i, (path, parent, size)) in files.iter().enumerate() {
        progress.check()?;
        let name = path.strip_prefix(parent)?;
        let mut input =
            File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
        let meta = input.metadata()?;
        let changed = || {
            format!(
                "File size changed while creating the ZIP. Try again. {}",
                path.display()
            )
        };
        ensure!(meta.len() == *size, "{}", changed());
        let mut options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .large_file(meta.len() >= 2 * 1024 * 1024 * 1024);
        if let Some(date) = local_zip_time(&meta) {
            options = options.last_modified_time(date);
        }
        zip.start_file_from_path(name, options)
            .with_context(|| format!("Cannot add {}", name.display()))?;
        // A file can keep growing after the scan. Never read past its budget.
        let mut remaining = *size;
        loop {
            progress.check()?;
            let n = input
                .read(&mut buf)
                .with_context(|| format!("Cannot read {}", path.display()))?;
            if n == 0 {
                ensure!(remaining == 0, "{}", changed());
                break;
            }
            ensure!(n as u64 <= remaining, "{}", changed());
            remaining -= n as u64;
            zip.write_all(&buf[..n])?;
        }
        progress.set(Phase::Compressing(i + 1, total));
    }
    zip.finish()?.flush()?;
    check_zip_size(temp.as_file().metadata()?.len())?;
    progress.check()?;
    save_zip(temp, dest, original)?;
    progress.set(Phase::Connecting);
    Ok(())
}
