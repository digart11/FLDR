//! RAR archive provider.
//!
//! This module is compiled only with the `rar` feature. It shells out to the
//! `UnRAR.exe` CLI for listing and extraction. The binary is resolved in order:
//! 1. Bundled next to the FLDR executable.
//! 2. WinRAR default install (`C:\Program Files\WinRAR\UnRAR.exe`).
//! 3. Bare `unrar` on the system PATH.

use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::common::{build_synthetic_ancestors, path_to_dir_key, write_to_dest};
use super::{check_cancel, make_entry, ArchiveCaps, ArchiveProvider, FileVisitor};
use fldr_model::file_entry::FileEntry;

#[allow(unused_imports)]
use unrar as _;

/// Pre-indexed, read-only view of a `.rar` / `.cbr` file.
pub struct RarProvider {
    path: PathBuf,
    /// `inner_dir` (with trailing '/') -> direct children entries
    index: HashMap<String, Vec<FileEntry>>,
    exact_names: HashMap<String, String>,
    encrypted: bool,
}

impl RarProvider {
    pub fn new(path: &Path) -> anyhow::Result<Self> {
        Self::new_cancellable(path, &AtomicBool::new(false))
    }

    pub(super) fn new_cancellable(path: &Path, cancel: &AtomicBool) -> anyhow::Result<Self> {
        check_cancel(cancel)?;
        let archive_arg = path_arg(path);
        let output = run_unrar(&["lt", "-c-", "-p-", "-scf", archive_arg.as_str()], cancel)?;
        let listing = String::from_utf8_lossy(&output.stdout);
        let encrypted = password_required(&output.stderr)
            || listing
                .lines()
                .any(|line| line.to_ascii_lowercase().contains("encrypted"));

        if encrypted {
            return Ok(Self {
                path: path.to_path_buf(),
                index: HashMap::new(),
                exact_names: HashMap::new(),
                encrypted,
            });
        }

        // `lb` can report success for a non-RAR file. Technical listings also
        // provide directory types (bare listings omit directory suffixes).
        anyhow::ensure!(
            listing
                .lines()
                .any(|line| line.trim().starts_with("Details: RAR")),
            "Invalid or unreadable RAR archive"
        );

        let mut index: HashMap<String, Vec<FileEntry>> = HashMap::new();
        let mut exact_names = HashMap::new();
        index.entry(String::new()).or_default();

        for record in technical_entries(&listing) {
            check_cancel(cancel)?;
            let original_name = record.name;
            let normalized = original_name.replace('\\', "/");
            exact_names.insert(normalized.clone(), original_name.to_string());
            let is_dir = record.is_dir;
            let inner = PathBuf::from(normalized.trim_end_matches('/'));
            let name = inner
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }

            let parent_key = inner.parent().map(path_to_dir_key).unwrap_or_default();
            build_synthetic_ancestors(path, &inner, &mut index);

            if is_dir {
                index.entry(path_to_dir_key(&inner)).or_default();
            }
            let siblings = index.entry(parent_key).or_default();
            if !siblings.iter().any(|entry| entry.path() == inner) {
                siblings.push(make_entry(path, inner, name, is_dir, record.size));
            }
        }

        Ok(Self {
            path: path.to_path_buf(),
            index,
            exact_names,
            encrypted,
        })
    }

    fn ensure_unencrypted(&self) -> anyhow::Result<()> {
        if self.encrypted {
            anyhow::bail!("PasswordRequired");
        }
        Ok(())
    }

    fn read_entry(&self, inner_path: &Path, cancel: &AtomicBool) -> anyhow::Result<Vec<u8>> {
        check_cancel(cancel)?;
        self.ensure_unencrypted()?;
        let name = inner_path.to_string_lossy().replace('\\', "/");
        let exact_name = match self.exact_names.get(&name) {
            Some(n) => n,
            None => anyhow::bail!("entry not found: {name}"),
        };

        let archive_arg = path_arg(&self.path);
        let output = run_unrar(
            &["p", "-inul", "-c-", "-p-", archive_arg.as_str(), exact_name],
            cancel,
        )?;
        if password_required(&output.stderr) {
            anyhow::bail!("PasswordRequired");
        }
        Ok(output.stdout)
    }
}

#[derive(Default)]
struct TechnicalEntry<'a> {
    name: &'a str,
    is_dir: bool,
    size: Option<u64>,
}

fn technical_entries(listing: &str) -> Vec<TechnicalEntry<'_>> {
    let mut entries = Vec::new();
    let mut current = TechnicalEntry::default();
    for line in listing.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("Name: ") {
            if !current.name.is_empty() {
                entries.push(current);
            }
            current = TechnicalEntry {
                name,
                ..Default::default()
            };
        } else if let Some(kind) = line.strip_prefix("Type: ") {
            current.is_dir = kind == "Directory";
        } else if let Some(bytes) = line.strip_prefix("Size: ") {
            current.size = bytes.parse().ok();
        }
    }
    if !current.name.is_empty() {
        entries.push(current);
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_precedes_resolving_or_launching_unrar() {
        let cancel = AtomicBool::new(true);
        let result = RarProvider::new_cancellable(Path::new("missing.rar"), &cancel);
        assert!(matches!(
            result
                .err()
                .unwrap()
                .downcast_ref::<super::super::ArchiveError>(),
            Some(super::super::ArchiveError::Cancelled)
        ));
    }

    #[test]
    fn technical_listing_preserves_unicode_directories_and_sizes() {
        let entries = technical_entries("Details: RAR 5\n Name: carpeta vacía\n Type: Directory\n\n Name: niño\\日本語.txt\n Type: File\n Size: 42\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "carpeta vacía");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].name, "niño\\日本語.txt");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, Some(42));
    }
}

impl ArchiveProvider for RarProvider {
    fn caps(&self) -> ArchiveCaps {
        ArchiveCaps {
            write: false,
            passwords: true,
            preserves_compression_on_rewrite: false,
        }
    }

    fn list(&self, inner_dir: &Path) -> anyhow::Result<Vec<FileEntry>> {
        self.ensure_unencrypted()?;
        let key = path_to_dir_key(inner_dir);
        Ok(self.index.get(&key).cloned().unwrap_or_default())
    }

    fn read_bytes(&self, inner_path: &Path) -> anyhow::Result<Box<dyn Read + Send>> {
        let data = self.read_entry(inner_path, &AtomicBool::new(false))?;
        Ok(Box::new(Cursor::new(data)))
    }

    fn visit_files(
        &self,
        paths: &[PathBuf],
        cancel: &AtomicBool,
        visit: &mut FileVisitor<'_>,
    ) -> anyhow::Result<()> {
        for path in paths {
            // Verify UnRAR's exit status before exposing any bytes to the writer.
            let data = self.read_entry(path, cancel)?;
            check_cancel(cancel)?;
            visit(path, &mut Cursor::new(data))?;
        }
        check_cancel(cancel)
    }

    fn extract_to(&self, inner_path: &Path, dest: &Path) -> anyhow::Result<()> {
        write_to_dest(dest, &self.read_entry(inner_path, &AtomicBool::new(false))?)
    }

    fn archive_path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
fn resolve_unrar_binary() -> anyhow::Result<PathBuf> {
    // 1. Check if unrar next to FLDR executable exists
    if let Some(bundled) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("unrar")))
        .filter(|path| path.is_file())
    {
        return Ok(bundled);
    }

    // 2. Check if which unrar returns a valid binary
    if let Ok(output) = Command::new("which").arg("unrar").output() {
        if output.status.success() {
            let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path_str.is_empty() {
                let path = PathBuf::from(path_str);
                if path.is_file() {
                    return Ok(path);
                }
            }
        }
    }

    // 3. Search in system PATH
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("unrar");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    // 4. Test executing `unrar` directly
    if Command::new("unrar").arg("-?").output().is_ok() {
        return Ok(PathBuf::from("unrar"));
    }

    anyhow::bail!(
        "El binario del sistema 'unrar' no está disponible. Se requiere instalar 'unrar' en el sistema (ej. 'sudo apt install unrar' o 'sudo pacman -S unrar') para abrir archivos RAR."
    )
}

#[cfg(windows)]
const UNRAR_EXE: &[u8] = include_bytes!("../../../vendor/unrar-bin/UnRAR.exe");

#[cfg(windows)]
fn resolve_unrar_binary() -> anyhow::Result<PathBuf> {
    use sha2::{Digest, Sha256};

    // 1. Check if bundled next to FLDR.exe
    if let Some(bundled) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("UnRAR.exe")))
        .filter(|path| path.is_file())
    {
        return Ok(bundled);
    }

    // 2. WinRAR default install
    let default_winrar = PathBuf::from(r"C:\Program Files\WinRAR\UnRAR.exe");
    if default_winrar.is_file() {
        return Ok(default_winrar);
    }

    // 3. User private data_dir/bin (SEC-02)
    let bin_dir = crate::util::config::data_dir().join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    let target = bin_dir.join("UnRAR.exe");

    let expected_hash = Sha256::digest(UNRAR_EXE);

    let needs_write = match std::fs::read(&target) {
        Ok(existing) => Sha256::digest(&existing) != expected_hash,
        Err(_) => true,
    };

    if needs_write {
        let tmp = bin_dir.join(format!("unrar-{}.tmp", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, UNRAR_EXE)?;
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&tmp, &target).or_else(|_| std::fs::write(&target, UNRAR_EXE))?;
    }

    Ok(target)
}

#[allow(dead_code)]
fn unrar_exe_path() -> anyhow::Result<PathBuf> {
    resolve_unrar_binary()
}

fn run_unrar(args: &[&str], cancel: &AtomicBool) -> anyhow::Result<Output> {
    check_cancel(cancel)?;
    let unrar = resolve_unrar_binary()?;
    let mut cmd = Command::new(&unrar);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    check_cancel(cancel)?;
    let child = cmd.spawn().map_err(|e| {
        anyhow::anyhow!(
            "Failed to run UnRAR at «{}»: {e}. Install WinRAR or place UnRAR.exe next to FLDR.exe.",
            unrar.display()
        )
    })?;
    let output = collect_output(child, cancel)?;
    if output.status.success() || password_required(&output.stderr) {
        Ok(output)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("unrar failed: {stderr}");
    }
}

/// Drain both pipes concurrently so neither can stall the other. Keep the
/// process handle here so Cancel targets only this invocation, never other jobs.
fn collect_output(mut child: Child, cancel: &AtomicBool) -> anyhow::Result<Output> {
    let mut stdout = child.stdout.take().expect("UnRAR stdout must be piped");
    let mut stderr = child.stderr.take().expect("UnRAR stderr must be piped");
    let worker = thread::current();
    thread::scope(|scope| {
        let drain = |pipe: &mut dyn Read| {
            let mut bytes = Vec::new();
            let result = pipe.read_to_end(&mut bytes);
            worker.unpark();
            result.map(|_| bytes)
        };
        let out = scope.spawn(move || drain(&mut stdout));
        let err = scope.spawn(move || drain(&mut stderr));
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if cancel.load(Ordering::Relaxed) {
                child.kill()?;
                break child.wait()?;
            }
            // Wake early on pipe closure. There is no extraction deadline.
            thread::park_timeout(Duration::from_millis(25));
        };
        check_cancel(cancel)?;
        let stdout = out
            .join()
            .map_err(|_| anyhow::anyhow!("UnRAR stdout reader failed"))??;
        let stderr = err
            .join()
            .map_err(|_| anyhow::anyhow!("UnRAR stderr reader failed"))??;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })
}

fn password_required(stderr: &[u8]) -> bool {
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    stderr.contains("password") || stderr.contains("encrypted")
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
