//! Read-only virtual file system over archive files (zip, tar.*).
//!
//! # Supported formats
//! - `.zip`, `.jar`, `.war`, `.ear` — via the `zip` crate
//! - `.tar` — plain tar
//! - `.tar.gz` / `.tgz` — gzip-compressed tar
//! - `.tar.bz2` / `.tbz2` — bzip2-compressed tar
//! - `.tar.xz` / `.txz` — xz-compressed tar
//! - `.tar.zst` / `.tzst` — zstd-compressed tar (unsupported, graceful error)

pub mod bomb_guard;
pub mod cache;
pub(crate) mod common;
#[cfg(feature = "rar")]
pub mod rar_backend;
pub mod sanitize;
#[cfg(feature = "sevenz")]
pub mod sevenz_backend;
pub mod tar_backend;
pub mod zip_backend;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use fldr_model::file_entry::{FileEntry, FileKind};

// ─── Capabilities ─────────────────────────────────────────────────────────────

/// What operations a given archive backend supports.
#[derive(Debug, Clone, Copy)]
pub struct ArchiveCaps {
    pub write: bool,
    pub passwords: bool,
    pub preserves_compression_on_rewrite: bool,
}

// ─── Error type ───────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum ArchiveError {
    PasswordRequired,
    WrongPassword,
    Corrupt {
        detail: String,
        partial: Option<Vec<FileEntry>>,
    },
    UnsupportedOp(&'static str),
    Io(std::io::Error),
    Cancelled,
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PasswordRequired => write!(f, "Password required"),
            Self::WrongPassword => write!(f, "Wrong password"),
            Self::Corrupt { detail, .. } => write!(f, "Corrupt archive: {detail}"),
            Self::UnsupportedOp(op) => write!(f, "Unsupported operation: {op}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Cancelled => write!(f, "Operation cancelled"),
        }
    }
}

impl std::error::Error for ArchiveError {}

// ─── Operation control (pause / cancel) ───────────────────────────────────────

const OP_RUNNING: u8 = 0;
const OP_PAUSED: u8 = 1;
const OP_CANCELLED: u8 = 2;

/// Shared control handle for archive operations.
///
/// Pass a clone to the background worker; keep the original to pause/cancel.
#[derive(Clone)]
pub struct OpCtrl(Arc<AtomicU8>);

impl OpCtrl {
    pub fn new() -> Self {
        Self(Arc::new(AtomicU8::new(OP_RUNNING)))
    }

    pub fn pause(&self) {
        let _ = self
            .0
            .compare_exchange(OP_RUNNING, OP_PAUSED, Ordering::SeqCst, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        let _ = self
            .0
            .compare_exchange(OP_PAUSED, OP_RUNNING, Ordering::SeqCst, Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.0.store(OP_CANCELLED, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.0.load(Ordering::Relaxed) == OP_PAUSED
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed) == OP_CANCELLED
    }

    /// Call at each entry boundary (and every ~1 MB during extraction).
    /// Blocks while paused; returns `Err(Cancelled)` if cancelled.
    pub fn checkpoint(&self) -> Result<(), ArchiveError> {
        loop {
            match self.0.load(Ordering::Relaxed) {
                OP_RUNNING => return Ok(()),
                OP_PAUSED => std::thread::sleep(Duration::from_millis(100)),
                _ => return Err(ArchiveError::Cancelled),
            }
        }
    }
}

impl Default for OpCtrl {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Public trait ────────────────────────────────────────────────────────────

/// Reads one requested file. Consume it through EOF or return an error.
pub type FileVisitor<'a> = dyn FnMut(&Path, &mut dyn Read) -> anyhow::Result<()> + 'a;

pub(super) fn check_cancel(cancel: &AtomicBool) -> anyhow::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ArchiveError::Cancelled.into());
    }
    Ok(())
}

/// Check cancellation even when a decoder consumes input internally (e.g.
/// walking over a skipped TAR member). Interrupted would be retried by read_exact.
struct CancelReader<'a, R>(R, &'a AtomicBool);

impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.1.load(Ordering::Relaxed) {
            return Err(std::io::Error::other(ArchiveError::Cancelled));
        }
        self.0.read(buf)
    }
}

impl<R: std::io::Seek> std::io::Seek for CancelReader<'_, R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

/// Read-only access to archive contents.
pub trait ArchiveProvider: Send + Sync {
    /// What this backend supports.
    fn caps(&self) -> ArchiveCaps {
        ArchiveCaps {
            write: false,
            passwords: false,
            preserves_compression_on_rewrite: false,
        }
    }
    /// List all entries directly inside `inner_dir`. Pass `Path::new("")` for the root.
    fn list(&self, inner_dir: &Path) -> anyhow::Result<Vec<FileEntry>>;
    /// Stream the raw bytes of `inner_path` (must be a file, not a directory).
    fn read_bytes(&self, inner_path: &Path) -> anyhow::Result<Box<dyn Read + Send>>;
    /// Visit the requested file paths once each. Solid providers may deliver them
    /// in archive order so the same block need not be decoded for every file.
    fn visit_files(
        &self,
        paths: &[PathBuf],
        cancel: &AtomicBool,
        visit: &mut FileVisitor<'_>,
    ) -> anyhow::Result<()> {
        for path in paths {
            check_cancel(cancel)?;
            let mut reader = self
                .read_bytes(path)
                .map_err(|e| anyhow::anyhow!("Cannot read {}: {e}", path.display()))?;
            check_cancel(cancel)?;
            visit(path, reader.as_mut())?;
        }
        check_cancel(cancel)
    }
    /// Extract `inner_path` into `dest` (creates/overwrites the destination file).
    fn extract_to(&self, inner_path: &Path, dest: &Path) -> anyhow::Result<()>;
    /// The archive file on disk.
    fn archive_path(&self) -> &Path;
}

// ─── Extension detection ─────────────────────────────────────────────────────

/// Detected archive format (used by `archive_format` and `open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    Tar(tar_backend::Compression),
    Rar,
    SevenZ,
}

/// Detect the archive format from `path`, handling double extensions
/// (`.tar.gz`, `.tar.bz2`, `.tar.xz`, `.tar.zst`) before the final extension.
pub fn archive_format(path: &Path) -> Option<ArchiveFormat> {
    let fname = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    // Double extensions first.
    if fname.ends_with(".tar.gz") {
        return Some(ArchiveFormat::Tar(tar_backend::Compression::Gzip));
    }
    if fname.ends_with(".tar.bz2") {
        return Some(ArchiveFormat::Tar(tar_backend::Compression::Bzip2));
    }
    if fname.ends_with(".tar.xz") {
        return Some(ArchiveFormat::Tar(tar_backend::Compression::Xz));
    }
    if fname.ends_with(".tar.zst") {
        return Some(ArchiveFormat::Tar(tar_backend::Compression::Zst));
    }
    // Single extension.
    match path
        .extension()?
        .to_string_lossy()
        .to_ascii_lowercase()
        .as_str()
    {
        "zip" | "jar" | "war" | "ear" => Some(ArchiveFormat::Zip),
        "rar" | "cbr" => Some(ArchiveFormat::Rar),
        "7z" | "cb7" => Some(ArchiveFormat::SevenZ),
        "tar" => Some(ArchiveFormat::Tar(tar_backend::Compression::None)),
        "tgz" => Some(ArchiveFormat::Tar(tar_backend::Compression::Gzip)),
        "tbz2" => Some(ArchiveFormat::Tar(tar_backend::Compression::Bzip2)),
        "txz" => Some(ArchiveFormat::Tar(tar_backend::Compression::Xz)),
        "tzst" => Some(ArchiveFormat::Tar(tar_backend::Compression::Zst)),
        _ => None,
    }
}

/// Returns `true` for file extensions FLDR can navigate into as archives.
pub fn is_archive_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "zip"
            | "jar"
            | "war"
            | "ear"
            | "rar"
            | "cbr"
            | "7z"
            | "cb7"
            | "tar"
            | "tgz"
            | "tbz2"
            | "txz"
            | "tzst"
    )
}

/// Returns `true` when `path` looks like a supported archive (by name/extension).
pub fn is_archive_path(path: &Path) -> bool {
    archive_format(path).is_some()
}

// ─── Factory ─────────────────────────────────────────────────────────────────

fn open_provider(
    path: &Path,
    #[allow(unused_variables)] password: Option<&str>,
    cancel: &AtomicBool,
) -> anyhow::Result<Arc<dyn ArchiveProvider>> {
    let provider: Arc<dyn ArchiveProvider> = match archive_format(path) {
        Some(ArchiveFormat::Zip) => {
            Arc::new(zip_backend::ZipProvider::new_cancellable(path, cancel)?)
        }
        Some(ArchiveFormat::Tar(compression)) => Arc::new(
            tar_backend::TarProvider::new_cancellable(path, compression, cancel)?,
        ),
        #[cfg(feature = "rar")]
        Some(ArchiveFormat::Rar) => {
            Arc::new(rar_backend::RarProvider::new_cancellable(path, cancel)?)
        }
        #[cfg(not(feature = "rar"))]
        Some(ArchiveFormat::Rar) => anyhow::bail!("RAR support is unavailable in this build"),
        #[cfg(feature = "sevenz")]
        Some(ArchiveFormat::SevenZ) => Arc::new(sevenz_backend::SevenzProvider::new_cancellable(
            path, password, cancel,
        )?),
        #[cfg(not(feature = "sevenz"))]
        Some(ArchiveFormat::SevenZ) => anyhow::bail!("7z support is unavailable in this build"),
        None => anyhow::bail!("Unsupported archive format"),
    };
    Ok(provider)
}

/// Read fresh metadata for extraction and retain the backend's reason on failure.
pub fn open_for_extraction(path: &Path) -> anyhow::Result<Arc<dyn ArchiveProvider>> {
    open_for_extraction_cancellable(path, &AtomicBool::new(false))
}

/// Open a fresh index while honoring cancellation during metadata reads.
pub fn open_for_extraction_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> anyhow::Result<Arc<dyn ArchiveProvider>> {
    check_cancel(cancel)?;
    let result = open_provider(path, None, cancel);
    // Decoder libraries wrap source I/O errors in format-specific errors.
    check_cancel(cancel)?;
    result
}

/// Open the archive at `path` with an optional password, using the provider cache.
///
/// Returns `None` if the format is unsupported or the file cannot be opened.
pub fn open_with(path: &Path, password: Option<&str>) -> Option<Arc<dyn ArchiveProvider>> {
    tracing::debug!(?path, fmt = ?archive_format(path), "archive::open_with");
    cache::get_or_open(path, |p| {
        open_provider(p, password, &AtomicBool::new(false))
            .inspect_err(|e| tracing::warn!(%e, ?p, "Archive open failed"))
            .ok()
    })
}

/// Open the archive at `path`. Wrapper around `open_with(path, None)`.
///
/// Returns `None` if the format is unsupported or the file cannot be opened.
pub fn open(path: &Path) -> Option<Arc<dyn ArchiveProvider>> {
    open_with(path, None)
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Build a `FileEntry` representing a virtual item inside an archive.
pub(crate) fn make_entry(
    archive: &Path,
    inner_path: PathBuf,
    name: String,
    is_dir: bool,
    size: Option<u64>,
) -> FileEntry {
    FileEntry::from(fldr_model::file_entry::FileEntryData {
        name: name.into(),
        path: inner_path,
        kind: if is_dir {
            FileKind::Dir
        } else {
            FileKind::File
        },
        size,
        modified: None,
        _is_hidden: false,
        _is_symlink: false,
        archive_root: Some(archive.to_path_buf()),
        recycle_info: None,
    })
}

/// Format a breadcrumb-style display path: `archive.zip › inner › dir`.
pub fn display_path(archive: &Path, inner: &Path) -> String {
    let archive_name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let inner_str = inner.to_string_lossy();
    if inner_str.is_empty() {
        archive_name
    } else {
        format!("{archive_name} › {}", inner_str.replace(['/', '\\'], " › "))
    }
}
