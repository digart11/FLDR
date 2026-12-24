//! 7z archive provider (read-only, supports AES encryption).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use sevenz_rust2::{Archive, BlockDecoder, Password};

#[path = "sevenz_source.rs"]
mod packed;
use packed::PackedSource;

use super::common::{build_synthetic_ancestors, path_to_dir_key, write_to_dest};
use super::{
    check_cancel, make_entry, ArchiveCaps, ArchiveError, ArchiveProvider, CancelReader, FileVisitor,
};
use fldr_model::file_entry::FileEntry;

fn decode_error(error: sevenz_rust2::Error) -> String {
    use sevenz_rust2::Error::*;
    match error {
        BadSignature(_) => {
            "Invalid 7z header. Check the file type and whether the download finished.".into()
        }
        NextHeaderCrcMismatch | ChecksumVerificationFailed => {
            "The 7z checksum failed. The archive may be damaged or incomplete.".into()
        }
        Io(e, _) if e.kind() == io::ErrorKind::UnexpectedEof => {
            "The 7z archive ended unexpectedly. Check whether the download finished.".into()
        }
        PasswordRequired | MaybeBadPassword(_) => {
            "This 7z archive requires a valid password.".into()
        }
        UnsupportedCompressionMethod(name) => format!("Unsupported 7z compression method: {name}"),
        other => format!("Cannot read the 7z archive: {other}"),
    }
}

/// Pre-indexed, read-only view of a `.7z` file.
///
/// Metadata is parsed at construction; `read_bytes` / `extract_to` re-open
/// the archive so the provider is `Send + Sync`.
pub struct SevenzProvider {
    path: PathBuf,
    /// `inner_dir` (with trailing '/') → direct children entries
    index: HashMap<String, Vec<FileEntry>>,
    password: Option<String>,
    encrypted: bool,
}

impl SevenzProvider {
    pub fn new(path: &Path, password: Option<&str>) -> anyhow::Result<Self> {
        Self::new_cancellable(path, password, &AtomicBool::new(false))
    }

    pub(super) fn new_cancellable(
        path: &Path,
        password: Option<&str>,
        cancel: &AtomicBool,
    ) -> anyhow::Result<Self> {
        check_cancel(cancel)?;
        let pw = password_obj(password);
        let mut source = PackedSource::new(CancelReader(File::open(path)?, cancel));
        let archive = match Archive::read(&mut source, &pw) {
            Ok(a) => a,
            Err(sevenz_rust2::Error::PasswordRequired) => {
                return Ok(Self {
                    path: path.to_path_buf(),
                    index: HashMap::new(),
                    password: password.map(String::from),
                    encrypted: true,
                });
            }
            Err(e) => anyhow::bail!("{}", decode_error(e)),
        };

        let mut index: HashMap<String, Vec<FileEntry>> = HashMap::new();
        index.entry(String::new()).or_default();

        for entry in &archive.files {
            check_cancel(cancel)?;
            if entry.is_anti_item {
                continue;
            }
            let normalized = entry.name().replace('\\', "/");
            let is_dir = entry.is_directory();
            let inner = PathBuf::from(normalized.trim_end_matches('/'));
            let name = inner
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }

            let size = if is_dir { None } else { Some(entry.size) };

            let parent_key = inner.parent().map(path_to_dir_key).unwrap_or_default();
            build_synthetic_ancestors(path, &inner, &mut index);

            let file_entry = make_entry(path, inner.clone(), name, is_dir, size);
            index.entry(parent_key).or_default().push(file_entry);
        }

        Ok(Self {
            path: path.to_path_buf(),
            index,
            password: password.map(String::from),
            encrypted: false,
        })
    }

    fn ensure_unlocked(&self) -> anyhow::Result<()> {
        if self.encrypted {
            anyhow::bail!("PasswordRequired");
        }
        Ok(())
    }

    fn read_entry_bytes(&self, inner_path: &Path) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.visit_files(
            &[inner_path.to_path_buf()],
            &AtomicBool::new(false),
            &mut |_, reader| {
                reader.read_to_end(&mut bytes)?;
                Ok(())
            },
        )?;
        Ok(bytes)
    }
}

impl ArchiveProvider for SevenzProvider {
    fn caps(&self) -> ArchiveCaps {
        ArchiveCaps {
            write: false,
            passwords: true,
            preserves_compression_on_rewrite: false,
        }
    }

    fn list(&self, inner_dir: &Path) -> anyhow::Result<Vec<FileEntry>> {
        self.ensure_unlocked()?;
        let key = path_to_dir_key(inner_dir);
        Ok(self.index.get(&key).cloned().unwrap_or_default())
    }

    fn read_bytes(&self, inner_path: &Path) -> anyhow::Result<Box<dyn Read + Send>> {
        let data = self.read_entry_bytes(inner_path)?;
        Ok(Box::new(Cursor::new(data)))
    }

    fn visit_files(
        &self,
        paths: &[PathBuf],
        cancel: &AtomicBool,
        visit: &mut FileVisitor<'_>,
    ) -> anyhow::Result<()> {
        self.ensure_unlocked()?;
        check_cancel(cancel)?;
        if paths.is_empty() {
            return Ok(());
        }
        let pw = password_obj(self.password.as_deref());
        let mut source = PackedSource::new(CancelReader(File::open(&self.path)?, cancel));
        let archive = Archive::read(&mut source, &pw);
        check_cancel(cancel)?;
        let archive = archive.map_err(|e| anyhow::anyhow!("{}", decode_error(e)))?;

        // Use the same normalized paths as the directory index. Keep the
        // caller's keys for the visitor even if the archive uses backslashes.
        let mut wanted: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let mut targets = vec![None; archive.files.len()];
        let mut last_in_block = vec![None; archive.blocks.len()];
        let mut empty = Vec::new();
        for (i, entry) in archive.files.iter().enumerate() {
            check_cancel(cancel)?;
            if entry.is_directory() || entry.is_anti_item {
                continue;
            }
            let name = entry.name().replace('\\', "/");
            let Some(path) = wanted.take(Path::new(name.trim_end_matches('/'))) else {
                continue;
            };
            if entry.has_stream {
                let block = archive.stream_map.file_block_index[i]
                    .ok_or_else(|| anyhow::anyhow!("Missing 7z block for {}", path.display()))?;
                targets[i] = Some(path);
                last_in_block[block] = Some(i);
            } else {
                empty.push(path);
            }
        }
        if let Some(missing) = wanted.iter().next() {
            anyhow::bail!("Missing 7z entry: {}", missing.display());
        }

        let mut discard = vec![0; 64 * 1024];
        for (block, last) in last_in_block.into_iter().enumerate() {
            let Some(last) = last else { continue };
            check_cancel(cancel)?;
            let mut index = archive.stream_map.block_first_file_index[block];
            // Streaming LZMA2 yields data at read boundaries. The MT reader can
            // buffer a whole solid work unit before the first output or cancel.
            let decoder = BlockDecoder::new(1, block, &archive, &pw, &mut source);
            let mut status = Ok(());
            let decoded = decoder.for_each_entries(&mut |entry, reader| {
                let selected = targets[index];
                index += 1;
                status = consume_member(reader, entry.size, selected, cancel, visit, &mut discard);
                // Stop at the last selected entry or on the first error. Keep
                // the visitor's original I/O or cancellation error intact.
                Ok(status.is_ok() && index <= last)
            });
            check_cancel(cancel)?;
            status?;
            decoded.map_err(|e| anyhow::anyhow!("7z block {}: {}", block + 1, decode_error(e)))?;
            anyhow::ensure!(index > last, "Incomplete 7z block {}", block + 1);
        }
        for path in empty {
            check_cancel(cancel)?;
            visit(path, &mut io::empty())?;
        }
        check_cancel(cancel)
    }

    fn extract_to(&self, inner_path: &Path, dest: &Path) -> anyhow::Result<()> {
        write_to_dest(dest, &self.read_entry_bytes(inner_path)?)
    }

    fn archive_path(&self) -> &Path {
        &self.path
    }
}

/// Keep the decoder aligned by draining unselected prefixes of solid blocks.
/// A short stream must fail while the caller still owns its partial output.
struct Member<'a> {
    input: &'a mut dyn Read,
    remaining: u64,
    cancel: &'a AtomicBool,
}

impl Read for Member<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other(ArchiveError::Cancelled));
        }
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let limit = self.remaining.min(buf.len() as u64) as usize;
        let n = self.input.read(&mut buf[..limit])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Truncated 7z entry",
            ));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

fn consume_member(
    input: &mut dyn Read,
    size: u64,
    selected: Option<&Path>,
    cancel: &AtomicBool,
    visit: &mut FileVisitor<'_>,
    discard: &mut [u8],
) -> anyhow::Result<()> {
    check_cancel(cancel)?;
    let mut member = Member {
        input,
        remaining: size,
        cancel,
    };
    if let Some(path) = selected {
        visit(path, &mut member)?;
        check_cancel(cancel)?;
        anyhow::ensure!(
            member.remaining == 0,
            "Incomplete 7z entry: {}",
            path.display()
        );
    } else {
        loop {
            let n = member.read(discard);
            check_cancel(cancel)?;
            if n? == 0 {
                break;
            }
        }
    }
    Ok(())
}

fn password_obj(pw: Option<&str>) -> Password {
    match pw {
        Some(s) => Password::from(s),
        None => Password::empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

    fn solid_fixture() -> (tempfile::TempDir, SevenzProvider) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.7z");
        let mut writer = ArchiveWriter::create(&path).unwrap();
        writer
            .push_archive_entry(ArchiveEntry::new_file("empty"), None::<io::Empty>)
            .unwrap();
        writer
            .push_archive_entries(
                vec![
                    ArchiveEntry::new_file("a"),
                    ArchiveEntry::new_file("prefix"),
                    ArchiveEntry::new_file("dir/b"),
                ],
                vec![
                    SourceReader::new(Cursor::new(b"first".to_vec())),
                    SourceReader::new(Cursor::new(vec![9; 150_000])),
                    SourceReader::new(Cursor::new(b"last".to_vec())),
                ],
            )
            .unwrap();
        writer
            .push_archive_entry(
                ArchiveEntry::new_file("second-block"),
                Some(Cursor::new(b"separate")),
            )
            .unwrap();
        drop(writer.finish().unwrap());
        let provider = SevenzProvider::new(&path, None).unwrap();
        (temp, provider)
    }

    #[test]
    fn solid_selection_drains_prefix_and_visits_empty_and_separate_files_once() {
        let (_temp, provider) = solid_fixture();
        let requested = ["second-block", "dir/b", "empty", "a"].map(PathBuf::from);
        let mut output = Vec::new();
        provider
            .visit_files(&requested, &AtomicBool::new(false), &mut |path, reader| {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes)?;
                output.push((path.to_owned(), bytes));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            output,
            vec![
                (PathBuf::from("a"), b"first".to_vec()),
                (PathBuf::from("dir/b"), b"last".to_vec()),
                (PathBuf::from("second-block"), b"separate".to_vec()),
                (PathBuf::from("empty"), Vec::new()),
            ]
        );
        assert_eq!(
            provider.read_entry_bytes(Path::new("dir/b")).unwrap(),
            b"last"
        );
        assert!(provider.read_entry_bytes(Path::new("missing")).is_err());
    }

    #[test]
    fn visitor_failure_or_cancellation_stops_the_block() {
        let (_temp, provider) = solid_fixture();
        let requested = ["a", "dir/b"].map(PathBuf::from);
        let cancel = AtomicBool::new(false);
        let mut seen = 0;
        let result = provider.visit_files(&requested, &cancel, &mut |_, _| {
            seen += 1;
            anyhow::bail!("test write failure")
        });
        assert_eq!(result.unwrap_err().to_string(), "test write failure");
        assert_eq!(seen, 1);
        let result = provider.visit_files(&requested[..1], &cancel, &mut |_, reader| {
            io::copy(reader, &mut io::sink())?;
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        });
        assert!(matches!(
            result.unwrap_err().downcast_ref::<ArchiveError>(),
            Some(ArchiveError::Cancelled)
        ));
    }

    #[test]
    fn cancellation_during_solid_prefix_drain_returns_typed_error() {
        struct StopAfterRead<'a>(&'a AtomicBool);
        impl Read for StopAfterRead<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert!(!self.0.swap(true, Ordering::Relaxed));
                buf.fill(1);
                Ok(buf.len())
            }
        }
        let cancel = AtomicBool::new(false);
        let error = consume_member(
            &mut StopAfterRead(&cancel),
            2048,
            None,
            &cancel,
            &mut |_, _| panic!("Skipped entries cannot reach the visitor"),
            &mut [0; 128],
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::Cancelled)
        ));
    }

    #[test]
    fn truncated_stream_is_an_error_before_a_file_can_be_counted_as_complete() {
        let cancel = AtomicBool::new(false);
        let mut bytes = b"abc".as_slice();
        let mut member = Member {
            input: &mut bytes,
            remaining: 4,
            cancel: &cancel,
        };
        let error = io::copy(&mut member, &mut io::sink()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}
