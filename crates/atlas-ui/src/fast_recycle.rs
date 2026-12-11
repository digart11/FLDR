//! Local NTFS recycling with a verified, restorable metadata/payload pair.
//! Windows does not expose a public API for registering these pairs with Explorer Undo.
#![allow(unsafe_code)]
use crate::delete_diagnostics::{self as diag, Key};

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions}, io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{ffi::{OsStrExt, OsStringExt}, fs::OpenOptionsExt, io::{AsRawHandle, FromRawHandle}},
    path::{Component, Path, PathBuf},
    sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(test)]
use std::time::Instant;
#[cfg(test)]
use std::os::windows::fs::MetadataExt;
use windows::{core::HSTRING, Win32::{
    Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::{Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER},
    Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
        GetFileInformationByHandle, GetFinalPathNameByHandleW, SetFileInformationByHandle,
        BY_HANDLE_FILE_INFORMATION, FILE_NAME_OPENED, GETFINALPATHNAMEBYHANDLE_FLAGS, VOLUME_NAME_GUID,
        FILE_RENAME_INFO, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FileRenameInfo, FileDispositionInfo, FileDispositionInfoEx,
        ReOpenFile, FILE_SHARE_MODE, FILE_FLAGS_AND_ATTRIBUTES},
    System::{Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD},
        Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken, ReleaseMutex, WaitForSingleObject}},
    UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO, SHChangeNotify, SHCNE_UPDATEDIR,
        SHCNF_FLUSHNOWAIT, SHCNF_PATHW},
}};
#[path = "operation_tree.rs"]
pub(super) mod tree;
#[path = "recycle_quota.rs"]
mod quota;

pub(crate) use quota::prewarm as prewarm_quota;

pub(super) const UNSAFE_ATTRIBUTES: u32 = 0x400 | 0x1000 | 0x40000 | 0x400000; // reparse, offline, recall
const DIRECTORY_FLAGS: u32 = 0x02000000 | 0x00200000; // backup semantics, open reparse point
const READ_ATTRIBUTES: u32 = 0x80;
const DELETE_ACCESS: u32 = 0x10000;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
static COUNTER: AtomicU64 = AtomicU64::new(0);

// Hold ownership from before the first quota snapshot until this native batch
// releases its bin handles. A user-wide lock also covers other FLDR processes
// and avoids having to acquire multiple bin locks in a particular order.
struct RecycleLock {
    handle: HANDLE,
    _same_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl RecycleLock {
    fn acquire(sid: &str, cancel: &AtomicBool) -> io::Result<Self> {
        let name = HSTRING::from(format!(r"Global\FLDRNativeRecycle-{sid}"));
        let handle = unsafe { CreateMutexW(None, false, &name) }.map_err(io_error)?;
        let error = loop {
            if cancel.load(Ordering::Relaxed) { break io::ErrorKind::Interrupted.into(); }
            match unsafe { WaitForSingleObject(handle, 50) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Ok(Self {
                    handle, _same_thread: std::marker::PhantomData,
                }),
                WAIT_TIMEOUT => {}
                _ => break io::Error::last_os_error(),
            }
        };
        unsafe { let _ = CloseHandle(handle); }
        Err(error)
    }
}

impl Drop for RecycleLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

pub(super) enum Outcome { Moved, Fallback, SharingViolation, Cancelled, Error(String) }
pub(super) fn enabled() -> bool {
    // Enabled for eligible local NTFS files and folders by default.
    // FLDR_FAST_RECYCLE=0 forces the Windows Shell implementation.
    std::env::var_os("FLDR_FAST_RECYCLE").as_deref()
        != Some(std::ffi::OsStr::new("0"))
}

struct Bin {
    path: PathBuf,
    _pins: Vec<File>,
    remaining: AtomicU64,
    usable: AtomicBool,
}

struct Reservation<'a> {
    bin: &'a Bin,
    size: u64,
    keep: bool,
}

impl Bin {
    fn reserve(&self, size: u64) -> Option<Reservation<'_>> {
        if !self.usable.load(Ordering::Acquire) { return None; }
        self.remaining.fetch_update(Ordering::AcqRel, Ordering::Relaxed, |left| left.checked_sub(size)).ok()?;
        Some(Reservation { bin: self, size, keep: false })
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.keep { self.bin.remaining.fetch_add(self.size, Ordering::Release); }
    }
}

pub(super) struct RecycleBatch {
    _lock: Option<RecycleLock>,
    sid: Option<String>,
    bins: HashMap<u8, Option<Bin>>,
    parents: HashMap<PathBuf, Option<DirectoryPins>>,
    changed_dirs: HashSet<PathBuf>,
    pub(super) undo: Option<Vec<atlas_model::undo::RecycledItem>>,
}

impl RecycleBatch {
    pub(super) fn new(record_undo: bool, cancel: &AtomicBool) -> Self {
        let sid = current_sid();
        let wait = diag::timer(Key::lock_wait);
        let lock = sid.as_deref().and_then(|sid| RecycleLock::acquire(sid, cancel).ok());
        drop(wait);
        let sid = if lock.is_none() {
            if sid.is_none() { diag::hit(Key::sid_failed); }
            None
        } else if policy_allows() {
            sid
        } else {
            diag::hit(Key::policy_disabled);
            None
        };
        Self {
            _lock: lock,
            sid,
            bins: HashMap::new(),
            parents: HashMap::new(),
            changed_dirs: HashSet::new(),
            undo: record_undo.then(Vec::new),
        }
    }

    fn prepare(&mut self, path: &Path) -> Option<u8> {
        let sid = self.sid.as_deref()?;
        let (root, parent) = ordinary_path(path).or_else(|| { diag::hit(Key::unsupported_path); None })?;
        self.bins.entry(root).or_insert_with_key(|letter| {
            let root = drive_path(*letter);
            if !is_fixed_ntfs(&root) { diag::hit(Key::volume_ineligible); return None; }
            let path = root.join("$Recycle.Bin").join(sid);
            let pins = {
                let _time = diag::timer(Key::bin_pins);
                pin_chain_shared(&path, 1 | 2).ok().or_else(|| { diag::hit(Key::bin_pin_failed); None })?
            };
            let limit = bin_limit_bytes(&root).or_else(|| { diag::hit(Key::quota_unknown); None })?;
            if limit == 0 { diag::hit(Key::quota_zero); return None; }
            let used = quota::usage(&root, &path, pins.last()?)
                .or_else(|| { diag::hit(Key::usage_failed); None })?;
            let remaining = limit.checked_sub(used)
                .or_else(|| { diag::hit(Key::over_capacity); None })?;
            Some(Bin { path, _pins: pins, remaining: AtomicU64::new(remaining), usable: AtomicBool::new(true) })
        }).as_ref()?;
        if !self.parents.contains_key(parent) {
            let mut directories = DirectoryPins::default();
            let ready = directories.pin(parent).is_some();
            self.parents.insert(parent.to_path_buf(), ready.then_some(directories));
        }
        self.parents.get(parent)?.as_ref().or_else(|| { diag::hit(Key::parent_pin_failed); None })?;
        Some(root)
    }

    pub(super) fn run(&mut self, paths: &[PathBuf], cancel: &AtomicBool,
        progress: impl Fn(&Path, u64) + Sync,
    ) -> Vec<Outcome> {
        let mut plan = Vec::with_capacity(paths.len());
        let prep = diag::timer(Key::plan);
        for path in paths {
            if cancel.load(Ordering::Relaxed) { break; }
            plan.push(self.prepare(path));
        }
        drop(prep);
        let mut completed = 0;
        let mut record = Vec::new();
        let record_undo = self.undo.is_some();
        let results: Vec<_> = plan.iter().zip(paths).map(|(root, path)| {
            let bin = self.bins.get(&(*root)?)?.as_ref()?;
            if cancel.load(Ordering::Relaxed) { return None; }
            progress(path, completed);
            completed += 1;
            let mut entry = None;
            let outcome = recycle_entry(path, bin, cancel, &mut record, record_undo.then_some(&mut entry));
            Some((outcome, entry))
        }).collect();
        let cancelled = cancel.load(Ordering::Relaxed);
        let mut outcomes = Vec::with_capacity(plan.len());
        for (index, result) in results.into_iter().enumerate() {
            let (mut outcome, mut entry) = result.unwrap_or(
                (if cancelled { Outcome::Cancelled } else { Outcome::Fallback }, None));
            if matches!(outcome, Outcome::SharingViolation) {
                if let Some(bin) = plan[index].and_then(|root| self.bins.get(&root)?.as_ref()) {
                    outcome = recycle_entry(&paths[index], bin, cancel, &mut record, record_undo.then_some(&mut entry));
                }
                if matches!(outcome, Outcome::SharingViolation) { outcome = Outcome::Fallback; }
            }
            if matches!(outcome, Outcome::Moved | Outcome::Error(_)) {
                if let Some(parent) = paths[index].parent().filter(|parent| !self.changed_dirs.contains(*parent)) {
                    self.changed_dirs.insert(parent.to_path_buf());
                }
                if let Some(bin) = plan[index].and_then(|root| self.bins.get(&root)?.as_ref()) {
                    if !self.changed_dirs.contains(&bin.path) { self.changed_dirs.insert(bin.path.clone()); }
                }
            }
            if let (Some(stack), Some(item)) = (&mut self.undo, entry) { stack.push(item); }
            outcomes.push(outcome);
        }
        if let Some(undo) = &self.undo {
            quota::note_commits(undo);
        }
        outcomes
    }
}

impl Drop for RecycleBatch {
    fn drop(&mut self) {
        self.parents.clear();
        self.bins.clear();
        for path in &self.changed_dirs { notify(SHCNE_UPDATEDIR, path); }
    }
}

fn recycle_entry(path: &Path, bin: &Bin, cancel: &AtomicBool, record: &mut Vec<u8>,
    undo: Option<&mut Option<atlas_model::undo::RecycledItem>>) -> Outcome
{
    if cancel.load(Ordering::Relaxed) { return Outcome::Cancelled; }
    if !bin.usable.load(Ordering::Acquire) { diag::hit(Key::bin_unusable); return Outcome::Fallback; }
    let (source, source_info) = match open_recycle_entry(path) {
        Ok(opened) => opened,
        Err(error) if error.raw_os_error() == Some(32) => { diag::hit(Key::sharing); return Outcome::SharingViolation; }
        Err(_) => { diag::hit(Key::source_open_failed); return Outcome::Fallback; }
    };
    if source_info.dwFileAttributes & UNSAFE_ATTRIBUTES != 0 {
        diag::hit(Key::attributes);
        return Outcome::Fallback;
    }
    let source_id = file_identity(&source_info);
    let scanned = if source_info.dwFileAttributes & 0x10 != 0 {
        let remaining = bin.remaining.load(Ordering::Relaxed);
        match source.try_clone().and_then(|handle| tree::scan(path, handle, source_info, tree::Purpose::Recycle { remaining }, cancel)) {
            Ok(scan) => Some(scan),
            Err(_) if cancel.load(Ordering::Relaxed) => return Outcome::Cancelled,
            Err(_) => { diag::hit(Key::scan_failed); return Outcome::Fallback; }
        }
    } else {
        None
    };
    let size = scanned.as_ref().map_or(
        u64::from(source_info.nFileSizeHigh) << 32 | u64::from(source_info.nFileSizeLow),
        |tree| tree.size,
    );
    let Some(mut charge) = bin.reserve(size) else { diag::hit(Key::reservation); return Outcome::Fallback; };
    if cancel.load(Ordering::Relaxed) { return Outcome::Cancelled; }
    let Some(ticks) = SystemTime::now().duration_since(UNIX_EPOCH).ok()
        .and_then(|time| time.as_nanos().checked_div(100))
        .and_then(|ticks| ticks.checked_add(116_444_736_000_000_000))
        .and_then(|ticks| u64::try_from(ticks).ok()) else { return Outcome::Fallback; };
    if encode_record(path, size, ticks, record).is_err() { diag::hit(Key::record_encoding); return Outcome::Fallback; }
    // Preserve non-Unicode extensions exactly, rather than replacing their code units.
    let extension = path.extension().map(|ext| {
        let mut text = std::ffi::OsString::from("."); text.push(ext); text
    }).unwrap_or_default();
    loop {
        if cancel.load(Ordering::Relaxed) { return Outcome::Cancelled; }
        let suffix = suffix(ticks, std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
        let mut iname = std::ffi::OsString::from(format!("$I{suffix}")); iname.push(&extension);
        let mut rname = std::ffi::OsString::from(format!("$R{suffix}")); rname.push(&extension);
        let info = bin.path.join(iname);
        let dest = bin.path.join(rname);
        diag::hit(Key::metadata);
        match fs::symlink_metadata(&dest) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(_) => { diag::hit(Key::destination_probe_failed); return Outcome::Fallback; }
        }
        // Exclusive creation and no delete/write sharing protect this exact metadata object.
        let record_open = diag::timer(Key::metadata_record_open);
        let mut metadata = match OpenOptions::new().read(true).write(true).create_new(true)
            .access_mode(0x80000000 | 0x40000000 | DELETE_ACCESS).share_mode(1).open(&info) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => { diag::hit(Key::record_open_failed); return Outcome::Fallback; }
        };
        drop(record_open);
        let record_write = diag::timer(Key::record_write);
        let written = metadata.write_all(record);
        drop(record_write);
        if let Err(error) = written {
            return cleanup_outcome(&metadata, &info, Outcome::Error(format!("Recycle metadata write failed: {error}")));
        }
        // Keep the exclusive writer until commit. Readers see the finished pair
        // after close, without an unsafe writer-to-reader sharing transition.
        let metadata_id = if undo.is_some() {
            match identity(&metadata) {
                Ok(id) => Some(id),
                Err(error) => return cleanup_outcome(&metadata, &info,
                    Outcome::Error(format!("Recycle metadata identity unavailable: {error}"))),
            }
        } else { None };
        // Synchronous Shell namespace enumeration cannot be a commit precondition:
        // the retained DELETE-capable source handle can prevent Shell readers from
        // seeing this item before the transaction closes those handles. Verify
        // the exact owned metadata bytes, payload object identity and old-path
        // absence here. Controlled Explorer Restore tests qualify compatibility.
        let verify = |file: &mut File| -> io::Result<()> {
            let _time = diag::timer(Key::verification);
            verify_pair(file, record, &source, source_id, path, &dest)
        };
        // The scan owns directory handles that deny delete sharing. Release
        // them before renaming the root, which is still pinned by `source`.
        drop(scanned);
        let result = transact(&mut metadata, &info, &dest, path, cancel, Some(source_id),
            |target| {
                let _time = diag::timer(Key::recycle_rename);
                let result = rename_handle(&source, target);
                if result.is_ok() && target == dest { diag::mutation(); }
                result
            }, verify, delete_metadata);
        if matches!(result, Outcome::Moved) {
            charge.keep = true;
            if let (Some(undo), Some(metadata_id)) = (undo, metadata_id) {
                *undo = Some(atlas_model::undo::RecycledItem {
                    original: path.to_path_buf(), payload: dest, metadata: info,
                    payload_id: source_id, metadata_id, size, ticks,
                });
            }
        } else if matches!(result, Outcome::Error(_)) {
            charge.keep = true;
            bin.usable.store(false, Ordering::Release);
        }
        return result;
    }
}

fn metadata_record(path: &Path, size: u64, ticks: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    encode_record(path, size, ticks, &mut bytes)?;
    Ok(bytes)
}

fn encode_record(path: &Path, size: u64, ticks: u64, bytes: &mut Vec<u8>) -> io::Result<()> {
    bytes.clear();
    bytes.extend_from_slice(&2u64.to_le_bytes()); bytes.extend_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(&ticks.to_le_bytes()); bytes.extend_from_slice(&[0; 4]);
    for unit in path.as_os_str().encode_wide() {
        if unit == 0 { return Err(io::Error::other("NUL in original path")); }
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&[0; 2]);
    let length = u32::try_from((bytes.len() - 28) / 2).map_err(io::Error::other)?;
    bytes[24..28].copy_from_slice(&length.to_le_bytes());
    Ok(())
}

fn suffix(ticks: u64, pid: u32, sequence: u64) -> String {
    // Mix *before* truncation. Reservations, not probabilistic uniqueness, ensure safety.
    let mut value = ticks ^ (u64::from(pid) << 32) ^ sequence.wrapping_mul(0x9e3779b97f4a7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
    format!("{:06X}", (value ^ (value >> 31)) & 0xffffff)
}

// Only unambiguous DOS names can be used to form an on-disk recycle record.
pub(super) fn ordinary_path(path: &Path) -> Option<(u8, &Path)> {
    let text = path.as_os_str().to_str()?;
    if text.split(['\\', '/']).skip(1).any(|part| part.is_empty() || part == "." || part == ".."
        || part.ends_with(['.', ' ']) || part.contains(':')) { return None; }
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else { return None; };
    let std::path::Prefix::Disk(letter) = prefix.kind() else { return None; };
    if components.next()? != Component::RootDir { return None; }
    let mut count = 0;
    for component in components {
        let Component::Normal(name) = component else { return None; };
        let name = name.to_str()?;
        if name.eq_ignore_ascii_case("$Recycle.Bin") || name.eq_ignore_ascii_case("System Volume Information") { return None; }
        count += 1;
    }
    (count > 0).then_some((letter.to_ascii_uppercase(), path.parent()?))
}

#[cfg(test)]
fn drive_root(path: &Path) -> Option<PathBuf> {
    ordinary_path(path).map(|(letter, _)| drive_path(letter))
}

pub(super) fn drive_path(letter: u8) -> PathBuf {
    PathBuf::from(format!("{}:\\", char::from(letter)))
}

fn open_recycle_entry(path: &Path) -> io::Result<(File, BY_HANDLE_FILE_INFORMATION)> {
    let _time = diag::timer(Key::source_open);

    let source = OpenOptions::new()
        .access_mode(DELETE_ACCESS | READ_ATTRIBUTES | SYNCHRONIZE_ACCESS)
        .share_mode(1 | 2)
        .custom_flags(DIRECTORY_FLAGS)
        .open(path)?;

    let info = file_info(&source)?;

    // Directories retain the original guarded access mode.
    // Reopening must not silently select a different object.
    if info.dwFileAttributes & 0x10 != 0 {
        let id = file_identity(&info);
        drop(source);

        let directory = open_entry(path, true)?;
        let current = file_info(&directory)?;

        if file_identity(&current) != id
            || current.dwFileAttributes & 0x10 == 0
        {
            return Err(io::Error::other(
                "Directory identity changed during recycle open"
            ));
        }

        return Ok((directory, current));
    }

    Ok((source, info))
}

pub(super) fn open_entry(path: &Path, movable: bool) -> io::Result<File> {
    let _time = diag::timer(Key::source_open);
    OpenOptions::new()
        .access_mode(if movable { DELETE_ACCESS | READ_ATTRIBUTES | SYNCHRONIZE_ACCESS | 1 } else { 0x80000000 })
        .share_mode(1 | 2).custom_flags(DIRECTORY_FLAGS).open(path)
}

#[cfg(test)]
fn open_directory(path: &Path, movable: bool) -> io::Result<File> {
    open_directory_shared(path, movable, 1 | 2)
}

pub(super) fn open_directory_shared(path: &Path, movable: bool, sharing: u32) -> io::Result<File> {
    open_directory_info(path, movable, sharing).map(|(file, _)| file)
}

pub(super) fn open_directory_info(path: &Path, movable: bool, sharing: u32) -> io::Result<(File, BY_HANDLE_FILE_INFORMATION)> {
    // FILE_LIST_DIRECTORY makes Windows enforce deny-delete sharing. Attribute-only
    // handles do not reliably prevent directory replacement.
    let file = OpenOptions::new().access_mode(READ_ATTRIBUTES | SYNCHRONIZE_ACCESS | 1 | if movable { DELETE_ACCESS } else { 0 })
        .share_mode(sharing).custom_flags(DIRECTORY_FLAGS).open(path)?;
    let info = file_info(&file)?;
    if info.dwFileAttributes & (0x10 | UNSAFE_ATTRIBUTES) != 0x10 {
        return Err(io::Error::other("Unsafe directory attributes"));
    }
    Ok((file, info))
}

#[cfg(test)]
fn pin_chain(path: &Path) -> io::Result<Vec<File>> {
    pin_chain_shared(path, 1 | 2)
}

fn pin_chain_shared(path: &Path, sharing: u32) -> io::Result<Vec<File>> {
    let mut paths: Vec<_> = path.ancestors().collect(); paths.reverse();
    paths.into_iter().map(|part| open_directory_shared(part, false, sharing)).collect()
}

pub(super) type Identity = (u32, u32, u32);

/// Reuse the shared segment of successive directory paths. Only the current
/// ancestry remains pinned, even for a selection spread across many directories.
#[derive(Default)]
pub(super) struct DirectoryPins {
    chain: Vec<(PathBuf, File)>,
    failed: Option<PathBuf>,
}

impl DirectoryPins {
    pub(super) fn pin(&mut self, path: &Path) -> Option<&File> {
        if self.chain.last().is_some_and(|(name, _)| name == path) {
            return self.chain.last().map(|(_, file)| file);
        }
        if self.failed.as_deref() == Some(path) { return None; }
        let mut missing = Vec::new();
        while self.chain.last().is_some_and(|(name, _)| !path.starts_with(name)) {
            self.chain.pop();
        }
        let last = self.chain.last().map(|(name, _)| name.as_path());
        missing.extend(path.ancestors().take_while(|part| Some(*part) != last));
        for name in missing.into_iter().rev() {
            let file = match open_directory_shared(name, false, 1 | 2) {
                Ok(file) if !self.chain.is_empty() || has_local_volume_guid(&file) => file,
                _ => {
                    self.failed = Some(path.to_path_buf());
                    return None;
                }
            };
            self.chain.push((name.to_path_buf(), file));
        }
        self.failed = None;
        self.chain.last().map(|(_, file)| file)
    }
}

fn has_local_volume_guid(file: &File) -> bool {
    // Network shares have no volume GUID. Require proof on the opened handle
    // as well as the earlier DOS drive-type check before touching the bin.
    const FLAGS: GETFINALPATHNAMEBYHANDLE_FLAGS =
        GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_GUID.0 | FILE_NAME_OPENED.0);
    let handle = HANDLE(file.as_raw_handle());
    let mut name = [0u16; 512];
    let len = unsafe { GetFinalPathNameByHandleW(handle, &mut name, FLAGS) } as usize;
    let volume_prefix = windows::core::w!(r"\\?\Volume{");
    let prefix = unsafe { volume_prefix.as_wide() };
    if len < name.len() {
        return name[..len].starts_with(prefix);
    }
    let mut name = vec![0u16; len];
    let len = unsafe { GetFinalPathNameByHandleW(handle, &mut name, FLAGS) } as usize;
    len < name.len() && name[..len].starts_with(prefix)
}

pub(super) fn canonical_directory(file: &File) -> Option<PathBuf> {
    let handle = HANDLE(file.as_raw_handle());
    let flags = VOLUME_NAME_GUID; // FILE_NAME_NORMALIZED is zero.
    let mut name = vec![0u16; 261];
    let mut len = unsafe { GetFinalPathNameByHandleW(handle, &mut name, flags) } as usize;
    if len >= name.len() {
        name.resize(len, 0);
        len = unsafe { GetFinalPathNameByHandleW(handle, &mut name, flags) } as usize;
    }
    (len != 0 && len < name.len()).then(|| PathBuf::from(std::ffi::OsString::from_wide(&name[..len])))
}

fn identity(file: &File) -> io::Result<Identity> {
    file_info(file).map(|info| file_identity(&info))
}

pub(super) fn file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let _time = diag::timer(Key::metadata);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(io_error)?;
    Ok(info)
}

fn file_identity(info: &BY_HANDLE_FILE_INFORMATION) -> Identity {
    (info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow)
}

pub(super) fn io_error(error: windows::core::Error) -> io::Error {
    let code = error.code().0 as u32;
    if code >> 16 == 0x8007 { io::Error::from_raw_os_error((code & 0xffff) as i32) }
    else { io::Error::other(error) }
}

pub(super) fn rename_handle(file: &File, target: &Path) -> io::Result<()> {
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    // FileName is NUL-terminated; FileNameLength excludes the terminator.
    let length = (offset + (name.len() + 1) * 2).max(std::mem::size_of::<FILE_RENAME_INFO>());
    let mut storage = vec![0u64; length.div_ceil(8)];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        // Zeroed ReplaceIfExists is FALSE. No copy fallback and no replacement.
        (*info).FileNameLength = u32::try_from(name.len() * 2).map_err(io::Error::other)?;
        std::ptr::copy_nonoverlapping(name.as_ptr(), storage.as_mut_ptr().cast::<u8>().add(offset).cast(), name.len());
        SetFileInformationByHandle(HANDLE(file.as_raw_handle()), FileRenameInfo,
            storage.as_ptr().cast(), u32::try_from(length).map_err(io::Error::other)?)
    }.map_err(io_error)
}

fn delete_metadata(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true.into() };
    let dispose = |file: &File| unsafe {
        SetFileInformationByHandle(HANDLE(file.as_raw_handle()), FileDispositionInfo,
            (&raw const info).cast(), std::mem::size_of_val(&info) as u32)
    }.map_err(io::Error::other);
    if let Ok(()) = dispose(file) { return Ok(()); }
    // Published metadata has a read-only anchor. Reopen the SAME object for
    // cleanup, never its pathname, after releasing the deny-delete read guard.
    dispose(&reopen_metadata(file, DELETE_ACCESS, 1 | 2 | 4)?)
}

fn reopen_metadata(file: &File, access: u32, sharing: u32) -> io::Result<File> {
    let handle = unsafe { ReOpenFile(HANDLE(file.as_raw_handle()), access,
        FILE_SHARE_MODE(sharing), FILE_FLAGS_AND_ATTRIBUTES(0x00200000)) }.map_err(io::Error::other)?;
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

#[cfg(test)]
struct MetadataReadGuard(std::cell::RefCell<Option<File>>);
#[cfg(test)]
impl MetadataReadGuard {
    fn cleanup(&self, file: &File) -> io::Result<()> {
        drop(self.0.borrow_mut().take());
        delete_metadata(file)
    }
}

#[cfg(test)]
fn metadata_read_guard(metadata: &mut File, path: &Path) -> io::Result<MetadataReadGuard> {
    let expected_id = identity(metadata)?;
    // Keep an object-identity anchor across the writer->reader handoff. ReOpenFile
    // reopens that object even if its name changes; DuplicateHandle would retain
    // the writer's file-object sharing state and would not fix this conflict.
    let anchor = reopen_metadata(metadata, 0x80000000, 1 | 2 | 4)?;
    drop(std::mem::replace(metadata, anchor));
    let guard = reopen_metadata(metadata, 0x80000000, 1)?;
    // A brief handoff window allowed rename/write access. Do not move the source
    // unless this exact metadata object still occupies its reserved pathname.
    if identity(&guard)? != expected_id || path_identity(path)? != expected_id
        || guard.metadata()?.file_attributes() & UNSAFE_ATTRIBUTES != 0 {
        return Err(io::Error::other("Reserved metadata identity/path changed during reader handoff"));
    }
    Ok(MetadataReadGuard(std::cell::RefCell::new(Some(guard))))
}

fn cleanup_outcome(file: &File, info: &Path, outcome: Outcome) -> Outcome {
    match delete_metadata(file) {
        Ok(()) => outcome,
        Err(error) => Outcome::Error(format!("Recycle metadata cleanup failed; retained {}: {error}", info.display())),
    }
}

// Injectable transitions allow fault tests without a live Recycle Bin. Never fall back
// after attempting the move: even a returned error must not cause a second deletion.
fn transact(
    metadata: &mut File, info: &Path, dest: &Path, original: &Path, cancel: &AtomicBool,
    known_source: Option<Identity>,
    mut rename: impl FnMut(&Path) -> io::Result<()>,
    mut verify: impl FnMut(&mut File) -> io::Result<()>,
    mut cleanup: impl FnMut(&File) -> io::Result<()>,
) -> Outcome {
    let cleanup_result = |cleanup: &mut dyn FnMut(&File) -> io::Result<()>, file: &File, result| {
        match cleanup(file) {
            Ok(()) => result,
            Err(error) => Outcome::Error(format!("Recycle metadata cleanup failed; retained {}: {error}", info.display())),
        }
    };
    if cancel.load(Ordering::Relaxed) { return cleanup_result(&mut cleanup, metadata, Outcome::Cancelled); }
    if let Err(error) = rename(dest) {
        // The retained source handle denies outside rename/delete. If that exact
        // object is still at the original path, only our metadata needs cleanup.
        if known_source.is_some_and(|expected| path_identity(original).ok() == Some(expected)) {
            return cleanup_result(&mut cleanup, metadata,
                Outcome::Error(format!("Native recycle move failed; source unchanged: {error}")));
        }
        // Do not discard recovery metadata when a mutation returned an ambiguous failure.
        return Outcome::Error(format!("Native recycle move failed: {error}. Retained metadata: {}; payload destination: {}; original: {}",
            info.display(), dest.display(), original.display()));
    }
    let verification = verify(metadata);
    if verification.is_ok() && !cancel.load(Ordering::Relaxed) { return Outcome::Moved; }
    if let Err(error) = rename(original) {
        // Keep BOTH objects; never discard recovery information after a failed rollback.
        return Outcome::Error(format!("Recycle verification/cancellation rollback failed: {error}. Payload: {}; metadata: {}; original: {}",
            dest.display(), info.display(), original.display()));
    }
    if known_source.is_some_and(|expected| path_identity(original).ok() != Some(expected)) {
        return Outcome::Error(format!("Rollback could not be verified. Retained metadata: {}; payload destination: {}; original: {}",
            info.display(), dest.display(), original.display()));
    }
    let outcome = if cancel.load(Ordering::Relaxed) { Outcome::Cancelled }
        else { Outcome::Error(format!("Native recycle verification failed; folder returned to original path: {}",
            verification.unwrap_err())) };
    cleanup_result(&mut cleanup, metadata, outcome)
}

fn path_identity(path: &Path) -> io::Result<Identity> {
    let file = OpenOptions::new().access_mode(READ_ATTRIBUTES).share_mode(1 | 2 | 4)
        .custom_flags(DIRECTORY_FLAGS).open(path)?;
    identity(&file)
}

fn verify_record(metadata: &mut File, expected: &[u8]) -> io::Result<()> {
    if metadata.metadata()?.len() != expected.len() as u64 { return Err(io::Error::other("Metadata length changed")); }
    metadata.seek(SeekFrom::Start(0))?;
    let mut bytes = [0; 512];
    for chunk in expected.chunks(bytes.len()) {
        let received = &mut bytes[..chunk.len()];
        metadata.read_exact(received)?;
        if &*received != chunk { return Err(io::Error::other("Metadata content changed")); }
    }
    Ok(())
}

fn verify_pair(metadata: &mut File, expected: &[u8], source: &File, id: Identity, original: &Path, _dest: &Path) -> io::Result<()> {
    diag::hit(Key::metadata);
    if metadata.metadata()?.len() != expected.len() as u64 {
        return Err(io::Error::other("Metadata length changed"));
    }
    if identity(source)? != id {
        return Err(io::Error::other("Payload identity changed"));
    }
    let _time = diag::timer(Key::old_path_probe);
    diag::hit(Key::metadata);
    match fs::symlink_metadata(original) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(io::Error::other("Original path no longer absent")),
    }
}

#[cfg(test)]
fn folder_size(root: &Path, cancel: &AtomicBool) -> io::Result<u64> {
    let (handle, info) = open_directory_info(root, false, 1)?;
    tree::scan(root, handle, info, tree::Purpose::Recycle { remaining: u64::MAX }, cancel).map(|tree| tree.size)
}

pub(super) fn restore_recycled(
    item: &atlas_model::undo::RecycledItem, originals: &mut DirectoryPins, bins: &mut DirectoryPins,
) -> io::Result<Option<io::Error>> {
    let unsafe_path = || io::Error::other("Recycle path could not be verified");
    let original_parent = ordinary_path(&item.original).ok_or_else(unsafe_path)?.1;
    let bin = item.payload.parent().ok_or_else(unsafe_path)?;
    if item.metadata.parent() != Some(bin) { return Err(unsafe_path()); }
    if originals.pin(original_parent).is_none() || bins.pin(bin).is_none() { return Err(unsafe_path()); }
    // Like recycling, restoring a regular payload only renames the object.
    // Requiring FILE_READ_DATA here would prevent Undo for a file the user
    // can legitimately move but cannot read.
    let (payload, info) = open_recycle_entry(&item.payload)?;
    if file_identity(&info) != item.payload_id || info.dwFileAttributes & UNSAFE_ATTRIBUTES != 0 {
        return Err(unsafe_path());
    }
    let mut metadata = OpenOptions::new().access_mode(0x80000000 | DELETE_ACCESS)
        .share_mode(1).custom_flags(DIRECTORY_FLAGS).open(&item.metadata)?;
    if identity(&metadata)? != item.metadata_id { return Err(unsafe_path()); }
    verify_record(&mut metadata, &metadata_record(&item.original, item.size, item.ticks)?)?;
    rename_handle(&payload, &item.original)?;
    // Commit leaves the restored payload intact even if the old record cannot be removed.
    Ok(delete_metadata(&metadata).err())
}

#[derive(Default)]
pub(super) struct PermanentDelete {
    volumes: Arc<Mutex<HashMap<u8, bool>>>,
    last_volume: Option<(u8, bool)>,
    parents: DirectoryPins,
}

impl PermanentDelete {
    pub(super) fn worker(&self) -> Self {
        Self { volumes: self.volumes.clone(), last_volume: None, parents: DirectoryPins::default() }
    }

    fn supports_volume(&mut self, letter: u8) -> bool {
        if let Some((_, supported)) = self.last_volume.filter(|(last, _)| *last == letter) {
            return supported;
        }
        let mut volumes = self.volumes.lock().unwrap_or_else(|error| error.into_inner());
        let supported = *volumes.entry(letter).or_insert_with_key(|letter| is_fixed_ntfs(&drive_path(*letter)));
        self.last_volume = Some((letter, supported));
        supported
    }

    /// `Ok(false)` permits Shell handoff only while the selected root is untouched.
    #[cfg(test)]
    pub(super) fn try_path(&mut self, path: &Path, cancel: &AtomicBool)
        -> Result<bool, (PathBuf, io::Error)>
    {
        self.try_parallel(path, cancel, 1)
    }

    pub(super) fn try_parallel(&mut self, path: &Path, cancel: &AtomicBool, workers: usize)
        -> Result<bool, (PathBuf, io::Error)>
    {
        let Some((root, parent)) = ordinary_path(path) else { return Ok(false); };
        if !self.supports_volume(root) || self.parents.pin(parent).is_none() { return Ok(false); }
        let changed = AtomicBool::new(false);
        match delete_tree(path, cancel, workers, &changed) {
            Ok(()) => Ok(true),
            Err(error) if changed.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) => Err(error),
            Err(_) => { diag::hit(Key::permanent_untouched); Ok(false) },
        }
    }
}

fn delete_tree(path: &Path, cancel: &AtomicBool, workers: usize, changed: &AtomicBool)
    -> Result<(), (PathBuf, io::Error)>
{
    let failure = |error| (path.to_path_buf(), error);
    tree::check_cancel(cancel).map_err(failure)?;
    let root = open_entry(path, true).map_err(failure)?;
    let root_info = file_info(&root).map_err(failure)?;
    let attributes = root_info.dwFileAttributes;
    if attributes & (UNSAFE_ATTRIBUTES & !0x400) != 0 {
        return Err(failure(io::Error::other("Offline entry requires Windows Shell")));
    }
    if attributes & (0x10 | 0x400) != 0x10 {
        return dispose(&root, cancel, changed).map_err(failure);
    }
    let tree = tree::scan(path, root, root_info, tree::Purpose::Delete, cancel).map_err(failure)?;
    let error = Mutex::new(None);
    let stopped = AtomicBool::new(false);
    let remove = |leaf: &tree::Leaf| {
        let file = path.join(&leaf.relative);
        let result = open_entry(&file, true).and_then(|handle| {
            let info = file_info(&handle)?;
            if !tree::same_id(&handle, &info, &leaf.id)?
                || info.dwFileAttributes & (UNSAFE_ATTRIBUTES | 0x10) != leaf.attributes & (UNSAFE_ATTRIBUTES | 0x10) {
                return Err(io::Error::other("Entry type changed during deletion"));
            }
            dispose(&handle, cancel, changed)
        });
        result.map_err(|error| (file, error))
    };
    // Hard-linked aliases can briefly deny each other's DELETE open. Retest
    // only those untouched names after the parallel handles have closed.
    let sharing = Mutex::new(Vec::new());
    tree::parallel(tree.leaves.len(), workers, |index| {
        if stopped.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) { return; }
        if let Err(failure) = remove(&tree.leaves[index]) {
            if failure.1.raw_os_error() == Some(32) {
                sharing.lock().unwrap().push(index);
            } else {
                stopped.store(true, Ordering::Relaxed);
                error.lock().unwrap().get_or_insert(failure);
            }
        }
    });
    if let Some(error) = error.into_inner().unwrap() { return Err(error); }
    for index in sharing.into_inner().unwrap() {
        tree::check_cancel(cancel).map_err(failure)?;
        remove(&tree.leaves[index])?;
    }
    for folder in tree.folders.into_iter().rev() {
        dispose(&folder.handle, cancel, changed).map_err(|error| {
            let entry = if folder.relative.as_os_str().is_empty() { path.to_path_buf() } else { path.join(&folder.relative) };
            (entry, error)
        })?;
    }
    Ok(())
}

fn dispose(file: &File, cancel: &AtomicBool, changed: &AtomicBool) -> io::Result<()> {
    tree::check_cancel(cancel)?;
    // Delete through the open object without clearing attributes shared with
    // other hard links. Access checks and sharing violations still apply.
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: windows::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO_EX_FLAGS(FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0),
    };
    let _time = diag::timer(Key::disposition);
    unsafe { SetFileInformationByHandle(HANDLE(file.as_raw_handle()),
        FileDispositionInfoEx, (&raw const disposition).cast(), std::mem::size_of_val(&disposition) as u32) }
        .map_err(io_error)?;
    diag::mutation();
    changed.store(true, Ordering::Relaxed);
    Ok(())
}

pub(super) fn is_fixed_ntfs(root: &Path) -> bool {
    let _time = diag::timer(Key::volume_probe);
    let root = HSTRING::from(root.as_os_str()); let mut buffer = [0u16; 32];
    (unsafe { GetDriveTypeW(&root) == 3 && GetVolumeInformationW(&root, None, None, None, None, Some(&mut buffer)).is_ok() })
        && String::from_utf16_lossy(&buffer).trim_end_matches('\0').eq_ignore_ascii_case("NTFS")
}

// A missing value is different from an unreadable or wrongly typed policy value.
fn reg_dword(hive: HKEY, key: &str, name: &str) -> io::Result<Option<u32>> {
    let mut value = 0u32; let mut size = 4u32;
    let status = unsafe { RegGetValueW(hive, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_DWORD,
        None, Some((&raw mut value).cast()), Some(&mut size)) };
    match status.0 {
        0 if size == 4 => Ok(Some(value)),
        2 | 3 => Ok(None),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}
fn policy_allows() -> bool {
    let _time = diag::timer(Key::policy);
    let key = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().all(|hive| {
        matches!(reg_dword(hive, key, "NoRecycleFiles"), Ok(None | Some(0)))
    })
}
fn bin_limit_bytes(root: &Path) -> Option<u64> {
    let _time = diag::timer(Key::quota);
    let mut volume = [0u16; 64];
    unsafe { GetVolumeNameForVolumeMountPointW(&HSTRING::from(root.as_os_str()), &mut volume) }.ok()?;
    let volume = String::from_utf16_lossy(&volume);
    let guid = volume.get(volume.find('{')?..=volume.find('}')?)?;
    let key = format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
    if !matches!(reg_dword(HKEY_CURRENT_USER, &key, "NukeOnDelete"), Ok(None | Some(0))) { return None; }
    let policy_key = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
    let user = reg_dword(HKEY_CURRENT_USER, policy_key, "RecycleBinSize").ok()?;
    let machine = reg_dword(HKEY_LOCAL_MACHINE, policy_key, "RecycleBinSize").ok()?;
    if let Some(percent) = user.into_iter().chain(machine).min() {
        let mut total = 0u64;
        unsafe { GetDiskFreeSpaceExW(&HSTRING::from(root.as_os_str()), None, Some(&raw mut total), None) }.ok()?;
        return Some(total / 100 * u64::from(percent.min(100)));
    }
    Some(u64::from(reg_dword(HKEY_CURRENT_USER, &key, "MaxCapacity").ok()??) * 1024 * 1024)
}
fn bin_bytes(root: &Path) -> Option<u64> {
    let _time = diag::timer(Key::usage);
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    unsafe { SHQueryRecycleBinW(&HSTRING::from(root.as_os_str()), &raw mut info) }.ok()?;
    u64::try_from(info.i64Size).ok()
}
fn current_sid() -> Option<String> {
    let _time = diag::timer(Key::sid);
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) }.ok()?;
    let mut len = 0u32;
    unsafe { let _ = GetTokenInformation(token, TokenUser, None, 0, &raw mut len); }
    if len == 0 { unsafe { let _ = CloseHandle(token); } return None; }
    let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
    let got = unsafe { GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), len, &raw mut len) };
    unsafe { let _ = CloseHandle(token); } got.ok()?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut text = windows::core::PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &raw mut text) }.ok()?;
    let result = unsafe { text.to_string().ok() };
    unsafe { let _ = LocalFree(Some(HLOCAL(text.0.cast()))); } result
}

pub(super) fn notify_directory(path: &Path) {
    notify(SHCNE_UPDATEDIR, path);
}

fn notify(event: windows::Win32::UI::Shell::SHCNE_ID, path: &Path) {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe { SHChangeNotify(event, SHCNF_PATHW | SHCNF_FLUSHNOWAIT, Some(wide.as_ptr().cast()), None); }
}

#[cfg(test)]
#[path = "fast_recycle_tests.rs"]
mod tests;
