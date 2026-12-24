use super::{io_error, open_directory_info, UNSAFE_ATTRIBUTES};
use crate::delete_diagnostics::{self as diag, Key};
use fldr_win_space::directory::enumerate_open_directory;
use std::{
    fs::File,
    io,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        OnceLock,
    },
};
use windows::Win32::{
    Foundation::{FILETIME, HANDLE},
    Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO,
    },
};

pub(crate) struct Folder {
    pub relative: PathBuf,
    pub depth: usize,
    pub handle: File,
    pub modified: FILETIME,
}

pub(crate) struct Leaf {
    pub relative: PathBuf,
    pub size: u64,
    pub attributes: u32,
    pub id: [u8; 16],
}

pub(crate) struct Tree {
    pub folders: Vec<Folder>,
    pub leaves: Vec<Leaf>,
    pub size: u64,
}

pub(crate) enum Purpose {
    Copy,
    Recycle { remaining: u64 },
    Delete,
}

/// Enumerates each directory once and keeps the opened ancestry stable until
/// execution. NTFS directory records supply name, type and size together.
pub(crate) fn scan(
    root: &Path,
    handle: File,
    info: BY_HANDLE_FILE_INFORMATION,
    purpose: Purpose,
    cancel: &AtomicBool,
) -> io::Result<Tree> {
    let _scan = diag::timer(Key::scan);
    let delete = matches!(purpose, Purpose::Delete);
    let retain_leaves = !matches!(purpose, Purpose::Recycle { .. });
    let limit = match purpose {
        Purpose::Recycle { remaining } => remaining,
        _ => u64::MAX,
    };
    let mut tree = Tree {
        folders: vec![Folder {
            relative: PathBuf::new(),
            depth: 0,
            modified: info.ftLastWriteTime,
            handle,
        }],
        leaves: Vec::new(),
        size: 0,
    };
    let mut scratch = vec![0; 64 * 1024 / 8];
    let mut visit = 0;
    while visit < tree.folders.len() {
        check_cancel(cancel)?;
        let folder = &tree.folders[visit];
        let mut children = Vec::new();
        let mut failure = None;
        let _enumeration = diag::timer(Key::directory);
        let mut entries = 0;
        let enumeration = enumerate_open_directory(&folder.handle, &mut scratch, |entry| {
            entries += 1;
            let result = (|| -> io::Result<()> {
                check_cancel(cancel)?;
                let unsupported = if delete {
                    UNSAFE_ATTRIBUTES & !0x400
                } else {
                    UNSAFE_ATTRIBUTES
                };
                if entry.attributes & unsupported != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Reparse or offline entry requires Windows Shell",
                    ));
                }
                if entry.attributes & (0x10 | 0x400) == 0x10 {
                    let child = folder.relative.join(entry.name);
                    let (handle, info) = open_directory_info(&root.join(&child), delete, 1)?;
                    if !same_id(&handle, &info, &entry.file_id)? {
                        return Err(io::Error::other("Directory changed during enumeration"));
                    }
                    children.push(Folder {
                        relative: child,
                        depth: folder.depth + 1,
                        handle,
                        modified: info.ftLastWriteTime,
                    });
                } else {
                    if let Purpose::Recycle { .. } = purpose {
                        tree.size = tree
                            .size
                            .checked_add(entry.size)
                            .filter(|size| *size <= limit)
                            .ok_or_else(|| io::Error::other("Recycle Bin capacity exceeded"))?;
                    }
                    if retain_leaves {
                        tree.leaves.push(Leaf {
                            // Quota-only scans never need the leaf path.
                            relative: folder.relative.join(entry.name),
                            size: entry.size,
                            attributes: entry.attributes,
                            id: entry.file_id,
                        });
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                failure = Some(error);
            }
            failure.is_none()
        });
        diag::add(Key::directory_entry, entries);
        enumeration?;
        if let Some(error) = failure {
            return Err(error);
        }
        tree.folders.extend(children);
        visit += 1;
    }
    Ok(tree)
}

pub(crate) fn same_id(
    handle: &File,
    info: &BY_HANDLE_FILE_INFORMATION,
    id: &[u8; 16],
) -> io::Result<bool> {
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index != 0 && *id == u128::from(index).to_le_bytes() {
        return Ok(true);
    }
    let mut actual = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&raw mut actual).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(io_error)?;
    Ok(*id != [0; 16] && actual.FileId.Identifier == *id)
}

pub(crate) fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

pub(crate) fn workers() -> usize {
    static WORKERS: OnceLock<usize> = OnceLock::new();
    *WORKERS.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from))
}

static ACTIVE_HELPERS: AtomicUsize = AtomicUsize::new(0);

struct Helper;

impl Helper {
    fn claim() -> Option<Self> {
        let limit = workers().saturating_sub(1);
        ACTIVE_HELPERS
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |used| {
                (used < limit).then_some(used + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        ACTIVE_HELPERS.fetch_sub(1, Ordering::Release);
    }
}

/// A single queue feeds the caller and its scoped workers. Each job is claimed
/// once, and a failure to create another worker keeps the plan executable.
pub(crate) fn parallel(count: usize, workers: usize, work: impl Fn(usize) + Sync) {
    parallel_with(count, workers, || (), |_, index| work(index));
}

pub(crate) fn parallel_with<T>(
    count: usize,
    workers: usize,
    init: impl Fn() -> T + Sync,
    work: impl Fn(&mut T, usize) + Sync,
) {
    if count == 0 {
        return;
    }
    let next = AtomicUsize::new(0);
    let run = || {
        let mut state = init();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                break;
            }
            work(&mut state, index);
        }
    };
    if workers <= 1 || count == 1 {
        run();
        return;
    }
    std::thread::scope(|scope| {
        let run = &run;
        for _ in 1..workers.min(count) {
            let Some(helper) = Helper::claim() else {
                break;
            };
            if std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let _helper = helper;
                    run();
                })
                .is_err()
            {
                break;
            }
        }
        run();
    });
}
