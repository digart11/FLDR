//! Opt-in external Copy protocol. The built-in Shell path remains the default.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, LocalFree, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE,
        HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    },
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, TOKEN_QUERY,
        TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    },
    System::{
        Pipes::{
            GetNamedPipeServerProcessId, SetNamedPipeHandleState,
            WaitNamedPipeW, PIPE_READMODE_MESSAGE,
        },
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{
            CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
            WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        },
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
    },
};

const MAGIC: u32 = 0x33585444;
const VERSION: u32 = 2;
const LEGACY_LIMIT: usize = 512 * 1024;
const LIMIT: usize = 16 * 1024 * 1024; // Cap memory and durable request/result records for one selection.
const MAX_ITEMS: usize = 64 * 1024;
const HELLO: u32 = 1;
const SUBMIT: u32 = 2;
const STATUS: u32 = 3;
const CANCEL: u32 = 4;
const HELLO_BATCH: u32 = 5;
const SUBMIT_BATCH: u32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum State {
    Ready = 1,
    Declined,
    Accepted,
    Running,
    Complete,
    Cancelled,
    Skipped,
    Failed,
    Partial,
    Unknown,
    Overlap,
    Preparing,
}

#[derive(Debug)]
pub struct Outcome {
    pub state: State,
    pub items: Vec<ItemResult>,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    NotProcessed, Moved, Skipped, Failed, Partial, Copied,
}

#[derive(Debug)]
pub struct ItemResult {
    pub source: PathBuf,
    pub actual: Option<PathBuf>,
    pub state: ItemState,
}

pub struct Intent {
    pub id: String,
    pub sources: Vec<PathBuf>,
    pub moving: bool,
    pub directory: PathBuf,
}
impl Intent {
    pub fn new(sources: Vec<PathBuf>, directory: PathBuf, moving: bool) -> io::Result<Self> {
        let guid =
            unsafe { windows::Win32::System::Com::CoCreateGuid() }.map_err(io::Error::other)?;
        Ok(Self {
            id: format!("{{{guid:?}}}").to_ascii_lowercase(),
            sources,
            moving,
            directory,
        })
    }
    fn frame(&self, command: u32) -> io::Result<Vec<u8>> {
        let mut frame = header(command);
        put_text(&mut frame, self.id.encode_utf16())?;
        if matches!(command, SUBMIT | SUBMIT_BATCH) {
            if !(1..=MAX_ITEMS).contains(&self.sources.len()) {
                return Err(invalid());
            }
            frame.extend(u32::from(self.moving).to_le_bytes());
            frame.extend((self.sources.len() as u32).to_le_bytes());
            put_text(&mut frame, self.directory.as_os_str().encode_wide())?;
            for source in &self.sources {
                put_text(&mut frame, source.as_os_str().encode_wide())?;
            }
        }
        Ok(frame)
    }
    pub fn file(&self, root: &Path) -> PathBuf {
        root.join(format!("{}.pending", self.id))
    }
}

struct Handle(HANDLE);
impl Handle {
    fn checked(raw: HANDLE) -> io::Result<Self> {
        if raw == 0 || raw == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(raw))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

// A message can exceed the initial buffer. Preserve its boundaries and the
// overlapped buffers until cancellation has completed.
fn pipe_io(
    pipe: &Handle, event: &Handle, deadline: Instant,
    start: impl FnOnce(*mut u32, *mut OVERLAPPED) -> i32,
) -> io::Result<(u32, bool)> {
    let mut op: OVERLAPPED = unsafe { std::mem::zeroed() };
    op.hEvent = event.0;
    let mut size = 0;
    if unsafe { windows_sys::Win32::System::Threading::ResetEvent(event.0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if start(&mut size, &mut op) != 0 { return Ok((size, false)); }
    let mut error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
        let timeout = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        if unsafe { WaitForSingleObject(event.0, timeout) } != WAIT_OBJECT_0 {
            unsafe {
                CancelIoEx(pipe.0, &op);
                GetOverlappedResult(pipe.0, &op, &mut size, 1);
            }
            return Err(io::ErrorKind::TimedOut.into());
        }
        if unsafe { GetOverlappedResult(pipe.0, &op, &mut size, 0) } != 0 { return Ok((size, false)); }
        error = io::Error::last_os_error();
    }
    if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
        return Ok((size, true));
    }
    Err(error)
}

fn session(pid: u32) -> io::Result<u32> {
    let mut value = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut value) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

fn sid(process: HANDLE) -> io::Result<String> {
    let mut token = 0;
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Handle(token);
    let mut len = 0;
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
    }
    if !(std::mem::size_of::<TOKEN_USER>()..=65536).contains(&(len as usize)) {
        return Err(invalid());
    }
    let mut data = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
    if unsafe { GetTokenInformation(token.0, TokenUser, data.as_mut_ptr().cast(), len, &mut len) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*data.as_ptr().cast::<TOKEN_USER>() };
    let mut raw = null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = unsafe {
        let len = (0..).find(|i| *raw.add(*i) == 0).unwrap();
        let result = String::from_utf16_lossy(std::slice::from_raw_parts(raw, len));
        LocalFree(raw.cast());
        result
    };
    Ok(result)
}

pub struct Connection {
    name: Vec<u16>,
    sid: String,
    session: u32,
}
impl Connection {
    pub fn discover() -> io::Result<Self> {
        let sid = sid(unsafe { GetCurrentProcess() })?;
        let session = session(unsafe { GetCurrentProcessId() })?;
        let name = format!(r"\\.\pipe\digART.CopyManager.Transfer.v2.{sid}.{session}")
            .encode_utf16()
            .chain([0])
            .collect();
        Ok(Self { name, sid, session })
    }

    fn exchange(&self, request: &[u8], send_attempted: &mut bool) -> io::Result<Vec<u8>> {
        let connect = || {
            Handle::checked(unsafe {
                CreateFileW(
                    self.name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    0,
                )
            })
        };
        let pipe = match connect() {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                if unsafe { WaitNamedPipeW(self.name.as_ptr(), 250) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                connect()?
            }
            other => other?,
        };
        let mut pid = 0;
        if unsafe { GetNamedPipeServerProcessId(pipe.0, &mut pid) } == 0
            || session(pid)? != self.session
        {
            return Err(invalid());
        }
        let peer =
            Handle::checked(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
        if sid(peer.0)? != self.sid {
            return Err(invalid());
        }
        if unsafe { SetNamedPipeHandleState(pipe.0, &PIPE_READMODE_MESSAGE, null(), null()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let event = Handle::checked(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let deadline = Instant::now() + Duration::from_secs(4);
        *send_attempted = true;
        let (written, more) = pipe_io(&pipe, &event, deadline, |size, op| unsafe {
            WriteFile(pipe.0, request.as_ptr(), request.len() as u32, size, op)
        })?;
        if more || written as usize != request.len() { return Err(invalid()); }
        let mut reply = Vec::new();
        loop {
            let start = reply.len();
            let capacity = (LIMIT - start).min(64 * 1024);
            if capacity == 0 { return Err(invalid()); }
            reply.resize(start + capacity, 0);
            let (size, more) = pipe_io(&pipe, &event, deadline, |size, op| unsafe {
                ReadFile(pipe.0, reply[start..].as_mut_ptr(), capacity as u32, size, op)
            })?;
            let size = if more { capacity } else { size as usize };
            if size > capacity { return Err(invalid()); }
            reply.truncate(start + size);
            if !more { return Ok(reply); }
        }
    }

    pub fn hello(&self) -> io::Result<State> {
        Ok(parse_reply(&self.exchange(&header(HELLO), &mut false)?, None)?.state)
    }
    fn supports_batch(&self) -> bool {
        self.exchange(&header(HELLO_BATCH), &mut false)
            .and_then(|bytes| parse_reply(&bytes, None)).is_ok_and(|reply| reply.state == State::Ready)
    }
    pub fn submit(&self, intent: &Intent) -> io::Result<Outcome> {
        self.command(SUBMIT, intent, &mut false)
    }
    pub fn status(&self, intent: &Intent) -> io::Result<Outcome> {
        self.command(STATUS, intent, &mut false)
    }
    pub fn cancel(&self, intent: &Intent) -> io::Result<Outcome> {
        self.command(CANCEL, intent, &mut false)
    }
    fn command(
        &self,
        command: u32,
        intent: &Intent,
        send_attempted: &mut bool,
    ) -> io::Result<Outcome> {
        parse_reply(
            &self.exchange(&intent.frame(command)?, send_attempted)?,
            Some(intent),
        )
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid external Copy frame")
}
fn header(command: u32) -> Vec<u8> {
    [MAGIC, VERSION, command]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}
fn put_text(target: &mut Vec<u8>, text: impl Iterator<Item = u16>) -> io::Result<()> {
    let text: Vec<_> = text.collect();
    if target.len() + 4 + text.len() * 2 > LIMIT || text.len() > 32_768 || text.contains(&0)
        || char::decode_utf16(text.iter().copied()).any(|unit| unit.is_err())
    {
        return Err(invalid());
    }
    target.extend_from_slice(&(text.len() as u32).to_le_bytes());
    target.extend(text.into_iter().flat_map(u16::to_le_bytes));
    Ok(())
}
fn take_word(bytes: &mut &[u8]) -> io::Result<u32> {
    let (part, rest) = bytes.split_at_checked(4).ok_or_else(invalid)?;
    *bytes = rest;
    Ok(u32::from_le_bytes(part.try_into().unwrap()))
}
fn take_text(bytes: &mut &[u8]) -> io::Result<OsString> {
    let count = take_word(bytes)? as usize;
    let (part, rest) = bytes
        .split_at_checked(count.checked_mul(2).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    *bytes = rest;
    let text: Vec<_> = part
        .chunks_exact(2)
        .map(|p| u16::from_le_bytes([p[0], p[1]]))
        .collect();
    if text.contains(&0) {
        return Err(invalid());
    }
    Ok(OsString::from_wide(&text))
}

fn parse_reply(mut bytes: &[u8], intent: Option<&Intent>) -> io::Result<Outcome> {
    if take_word(&mut bytes)? != MAGIC || take_word(&mut bytes)? != VERSION {
        return Err(invalid());
    }
    let state = match take_word(&mut bytes)? {
        1 => State::Ready,
        2 => State::Declined,
        3 => State::Accepted,
        4 => State::Running,
        5 => State::Complete,
        6 => State::Cancelled,
        7 => State::Skipped,
        8 => State::Failed,
        9 => State::Partial,
        10 => State::Unknown,
        11 => State::Overlap,
        12 => State::Preparing,
        _ => return Err(invalid()),
    };
    let detail = take_text(&mut bytes)?.to_string_lossy().into_owned();
    let count = take_word(&mut bytes)? as usize;
    if count > MAX_ITEMS || (intent.is_none() && count != 0) {
        return Err(invalid());
    }
    if let Some(intent) = intent {
        if state == State::Ready || (count != 0 && count != intent.sources.len())
            || (count == 0 && matches!(state, State::Complete | State::Partial | State::Skipped)) {
            return Err(invalid());
        }
    }
    let mut items = Vec::with_capacity(count);
    for index in 0..count {
        let item = match take_word(&mut bytes)? {
            0 | 4 => ItemState::NotProcessed,
            1 => ItemState::Moved,
            2 => ItemState::Skipped,
            3 => ItemState::Failed,
            5 => ItemState::Partial,
            6 => ItemState::Copied,
            _ => return Err(invalid()),
        };
        let source = PathBuf::from(take_text(&mut bytes)?);
        let actual = PathBuf::from(take_text(&mut bytes)?);
        let intent = intent.ok_or_else(invalid)?;
        let actual = (!actual.as_os_str().is_empty()).then_some(actual);
        if source != intent.sources[index]
            || actual.as_ref().is_some_and(|path| path.parent() != Some(&intent.directory))
            || (matches!(item, ItemState::Moved | ItemState::Copied) && actual.is_none())
            || (item == ItemState::Moved && !intent.moving)
            || (item == ItemState::Copied && intent.moving) {
            return Err(invalid());
        }
        items.push(ItemResult { source, actual, state: item });
    }
    if !bytes.is_empty() || (state == State::Complete
        && items.iter().any(|item| !matches!(item.state, ItemState::Moved | ItemState::Copied))) {
        return Err(invalid());
    }
    Ok(Outcome { state, items, detail })
}

fn load_file(path: &Path) -> io::Result<Intent> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(invalid());
    }
    let mut frame = bytes.as_slice();
    if take_word(&mut frame)? != MAGIC
        || take_word(&mut frame)? != VERSION
        || take_word(&mut frame)? != SUBMIT
    {
        return Err(invalid());
    }
    let id = take_text(&mut frame)?
        .into_string()
        .map_err(|_| invalid())?;
    let moving = match take_word(&mut frame)? {
        0 => false, 1 => true, _ => return Err(invalid()),
    };
    let count = take_word(&mut frame)? as usize;
    if !(1..=MAX_ITEMS).contains(&count) { return Err(invalid()); }
    let directory = PathBuf::from(take_text(&mut frame)?);
    let sources = (0..count).map(|_| take_text(&mut frame).map(PathBuf::from))
        .collect::<io::Result<Vec<_>>>()?;
    if !frame.is_empty()
        || !sources.iter().all(|source| source.is_absolute())
        || !directory.is_absolute()
        || id.len() != 38
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b"{}-".contains(&b))
        || path.file_stem().and_then(|name| name.to_str()) != Some(&id)
    {
        return Err(invalid());
    }
    Ok(Intent { id, sources, directory, moving })
}

pub fn pending(root: &Path) -> io::Result<Vec<Intent>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    entries
        .filter_map(|entry| match entry {
            Ok(entry) if entry.path().extension().is_some_and(|e| e == "pending") => {
                Some(load_file(&entry.path()))
            }
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
        .collect()
}

fn unresolved_overlap(root: &Path, sources: &[PathBuf], directory: &Path, moving: bool) -> io::Result<bool> {
    let names: HashSet<_> = sources.iter().filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_ascii_lowercase()).collect();
    let source_paths: HashSet<_> = sources.iter().map(|path| path.to_string_lossy().to_ascii_lowercase()).collect();
    let directory = canonical_dos_path(directory).unwrap_or_else(|| directory.to_path_buf());
    Ok(pending(root)?.iter().any(|job| {
        let same_dir = job
            .directory
            .to_string_lossy()
            .eq_ignore_ascii_case(&directory.to_string_lossy());
        job.sources.iter().any(|previous| {
            (same_dir && previous.file_name().is_some_and(|name|
                names.contains(&name.to_string_lossy().to_ascii_lowercase())))
                || ((job.moving || moving) && source_paths.contains(&previous.to_string_lossy().to_ascii_lowercase()))
        })
    }))
}

fn reserve(root: &Path, intent: &Intent) -> io::Result<bool> {
    let frame = intent.frame(SUBMIT)?;
    fs::create_dir_all(root)?;
    // Windows releases the exclusive handle on process exit. Keep the reusable file.
    let _lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(root.join("admission.lock"))?;
    if unresolved_overlap(root, &intent.sources, &intent.directory, intent.moving)? {
        return Ok(false);
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(intent.file(root))?;
    file.write_all(&frame)?;
    file.sync_all()?;
    Ok(true)
}

pub fn acknowledge(root: &Path, intent: &Intent, outcome: &Outcome) -> io::Result<()> {
    if !matches!(
        outcome.state,
        State::Unknown | State::Accepted | State::Running | State::Preparing
    ) {
        fs::remove_file(intent.file(root))?;
    }
    Ok(())
}

fn unknown(detail: impl Into<String>) -> Outcome {
    Outcome {
        state: State::Unknown,
        items: Vec::new(),
        detail: detail.into(),
    }
}

fn local_path(path: &Path, need_directory: bool, ordinary_parents: &mut HashMap<PathBuf, bool>) -> bool {
    if !matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), std::path::Prefix::Disk(_)))
        || !path.is_absolute()
    {
        return false;
    }
    if !fs::symlink_metadata(path)
        .is_ok_and(|m| (m.is_dir() || (!need_directory && m.is_file())) && m.file_attributes() & 0x5400 == 0)
    {
        return false;
    }
    path.ancestors().skip(1).all(|ancestor| {
        if let Some(ordinary) = ordinary_parents.get(ancestor) { return *ordinary; }
        let ordinary = fs::symlink_metadata(ancestor).is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0);
        ordinary_parents.insert(ancestor.to_path_buf(), ordinary);
        ordinary
    })
}

fn canonical_dos_path(path: &Path) -> Option<PathBuf> {
    let full = path.canonicalize().ok()?;
    let prefix: Vec<_> = r"\\?\".encode_utf16().collect();
    let units: Vec<_> = full.as_os_str().encode_wide().collect();
    Some(PathBuf::from(OsString::from_wide(
        units.strip_prefix(prefix.as_slice()).unwrap_or(&units),
    )))
}

pub enum Dispatch {
    Native,
    External(Intent, Outcome),
    Blocked(Outcome),
}

/// The local intent precedes submission. After any ambiguous Submit, only query or cancel.
pub fn dispatch(root: &Path, sources: Vec<PathBuf>, directory: PathBuf, moving: bool, stop: &AtomicBool) -> Dispatch {
    // A previously owned Move may already have removed some of these sources.
    // Detect its receipt before considering native fallback for an ineligible path.
    match unresolved_overlap(root, &sources, &directory, moving) {
        Ok(false) => {}
        Ok(true) => return Dispatch::Blocked(unknown("An earlier transfer to this target is still unresolved.")),
        Err(_) => return Dispatch::Blocked(unknown("External transfer recovery records could not be checked.")),
    }
    let mut ordinary_parents = HashMap::new();
    if !(1..=MAX_ITEMS).contains(&sources.len())
        || !sources.iter().all(|source| local_path(source, false, &mut ordinary_parents))
        || !local_path(&directory, true, &mut ordinary_parents) {
        return Dispatch::Native;
    }
    let Some(sources) = sources.iter().map(|source| canonical_dos_path(source)).collect::<Option<Vec<_>>>() else {
        return Dispatch::Native;
    };
    let Some(directory) = canonical_dos_path(&directory) else {
        return Dispatch::Native;
    };
    let intent = match Intent::new(sources, directory, moving) {
        Ok(intent) => intent,
        Err(_) => return Dispatch::Native,
    };
    let Ok(frame) = intent.frame(SUBMIT) else { return Dispatch::Native; };
    let batch = intent.sources.len() > 128 || frame.len() > LEGACY_LIMIT;
    // Check unresolved overlaps before probing availability. Otherwise closing the endpoint
    // could turn a second request into a native copy despite an outstanding owner.
    match reserve(root, &intent) {
        Ok(true) => {}
        Ok(false) => {
            return Dispatch::Blocked(unknown(
                "An earlier copy to this target is still unresolved.",
            ))
        }
        Err(_) => {
            return Dispatch::Blocked(unknown(
                "The external Copy intent could not be recorded safely.",
            ))
        }
    }
    let connection = Connection::discover().ok();
    if stop.load(Ordering::Acquire) {
        return Dispatch::External(
            intent,
            Outcome {
                state: State::Cancelled,
                items: Vec::new(),
                detail: String::new(),
            },
        );
    }
    if let Some(connection) = connection.filter(|pipe| {
        if batch { pipe.supports_batch() } else { pipe.hello().ok() == Some(State::Ready) }
    }) {
        if !stop.load(Ordering::Acquire) {
            let mut send_attempted = false;
            let mut frame = frame;
            if batch { frame[8..12].copy_from_slice(&SUBMIT_BATCH.to_le_bytes()); }
            let result = connection.exchange(&frame, &mut send_attempted)
                .and_then(|reply| parse_reply(&reply, Some(&intent)));
            if result.is_err() && !send_attempted {
                return forget_for_native(root, intent);
            }
            let result = result.ok();
            let outcome = match result {
                Some(result) if result.state == State::Declined => {
                    return forget_for_native(root, intent);
                }
                Some(result)
                    if !matches!(
                        result.state,
                        State::Accepted | State::Running | State::Unknown | State::Preparing
                    ) =>
                {
                    result
                }
                    result => watch(&connection, &intent, stop, result.is_some_and(|reply|
                        matches!(reply.state, State::Accepted | State::Running))),
            };
            if outcome.state == State::Declined {
                return forget_for_native(root, intent);
            }
            return Dispatch::External(intent, outcome);
        }
    }
    forget_for_native(root, intent)
}

fn forget_for_native(root: &Path, intent: Intent) -> Dispatch {
    match fs::remove_file(intent.file(root)) {
        Ok(()) => Dispatch::Native,
        Err(_) => Dispatch::External(intent, unknown("Could not release the local Copy intent.")),
    }
}

pub fn recover(intent: &Intent, stop: &AtomicBool) -> Outcome {
    let mut result = Connection::discover().map_or_else(
        |_| unknown("External Copy status unavailable."),
        |pipe| watch(&pipe, intent, stop, false),
    );
    // Diagnostic only. Never accept ownership, a destination or completion
    // from a log file. Require the same request and a validated unknown reply.
    if result.state == State::Unknown {
        if let Some(root) = std::env::var_os("LOCALAPPDATA") {
            let logs = PathBuf::from(root).join("digART Copy Manager").join("Logs").join("ExternalTransferV2");
            if let Some(detail) = historical_detail(&logs, intent) { result.detail = detail; }
        }
    }
    result
}

fn historical_detail(logs: &Path, intent: &Intent) -> Option<String> {
    let saved = load_file(&logs.join(format!("{}.request", intent.id))).ok()?;
    if saved.frame(SUBMIT).ok()? != intent.frame(SUBMIT).ok()? { return None; }
    let mut bytes = Vec::new();
    fs::File::open(logs.join(format!("{}.result", intent.id))).ok()?
        .take((LIMIT + 1) as u64).read_to_end(&mut bytes).ok()?;
    if bytes.len() > LIMIT { return None; }
    let reply = parse_reply(&bytes, Some(intent)).ok()?;
    (reply.state == State::Unknown && !reply.detail.is_empty()).then_some(reply.detail)
}

fn watch(pipe: &Connection, intent: &Intent, stop: &AtomicBool, mut owned: bool) -> Outcome {
    let mut last_contact = Instant::now();
    let mut cancel_sent = false;
    let mut latest = None;
    loop {
        let response = if !cancel_sent && stop.load(Ordering::Acquire) {
            pipe.cancel(intent).inspect(|_| cancel_sent = true)
        } else {
            pipe.status(intent)
        };
        match response {
            Ok(result) if matches!(result.state, State::Accepted | State::Running | State::Preparing) => {
                owned |= matches!(result.state, State::Accepted | State::Running);
                last_contact = Instant::now()
            }
            Ok(result) if owned && result.state == State::Declined => {
                return unknown("Copy Manager gave inconsistent status for an owned transfer.");
            }
            Ok(result) if result.state != State::Unknown => return result,
            Ok(result) if !result.detail.is_empty() || !result.items.is_empty() => {
                if last_contact.elapsed() >= Duration::from_secs(6) { return result; }
                latest = Some(result);
            }
            _ if last_contact.elapsed() >= Duration::from_secs(6) => {
                if let Some(result) = latest { return result; }
                return unknown(format!(
                    "Copy status is unresolved. Request {}. A native copy was not started.",
                    intent.id
                ));
            }
            _ => {}
        }
        thread::sleep(Duration::from_millis(180));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_and_path_frame_round_trip() {
        let root = std::env::temp_dir().join(format!(
            "external-copy-test-{:?}",
            unsafe { windows::Win32::System::Com::CoCreateGuid() }.unwrap()
        ));
        let source = PathBuf::from(r"C:\input\sample.txt");
        let directory = PathBuf::from(r"C:\output");
        let intent = Intent::new(vec![source.clone()], directory.clone(), true).unwrap();
        assert_eq!(intent.id.len(), 38);
        assert!(intent.id.starts_with('{') && intent.id.ends_with('}'));
        assert!(reserve(&root, &intent).unwrap());
        let request = root.join(format!("{}.request", intent.id));
        let result = root.join(format!("{}.result", intent.id));
        fs::write(&request, intent.frame(SUBMIT).unwrap()).unwrap();
        let mut response = header(10);
        put_text(&mut response, "publication failed".encode_utf16()).unwrap();
        response.extend(0u32.to_le_bytes());
        fs::write(&result, response).unwrap();
        assert_eq!(historical_detail(&root, &intent).as_deref(), Some("publication failed"));
        fs::write(&request, b"invalid").unwrap();
        assert!(historical_detail(&root, &intent).is_none());
        fs::remove_file(request).unwrap();
        fs::remove_file(result).unwrap();
        let loaded = pending(&root).unwrap().pop().unwrap();
        assert_eq!(
            (loaded.id, loaded.sources, loaded.directory, loaded.moving),
            (intent.id.clone(), vec![source], directory, true)
        );
        assert!(!reserve(&root, &intent).unwrap());
        acknowledge(&root, &intent, &unknown("transport failure")).unwrap();
        assert_eq!(pending(&root).unwrap().len(), 1);
        fs::remove_file(intent.file(&root)).unwrap();
        fs::remove_file(root.join("admission.lock")).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn only_verified_child_destinations_are_reported() {
        let intent = Intent::new(vec![r"C:\input\sample.txt".into()], r"C:\output".into(), false).unwrap();
        for (path, valid) in [
            (r"C:\output\sample (2).txt", true),
            (r"C:\other\sample.txt", false),
            ("", false),
        ] {
            let mut frame = header(State::Complete as u32);
            put_text(&mut frame, "".encode_utf16()).unwrap();
            frame.extend(1u32.to_le_bytes());
            frame.extend(6u32.to_le_bytes());
            put_text(&mut frame, intent.sources[0].as_os_str().encode_wide()).unwrap();
            put_text(&mut frame, path.encode_utf16()).unwrap();
            assert_eq!(parse_reply(&frame, Some(&intent)).is_ok(), valid);
        }
    }

    #[test]
    fn twenty_thousand_individual_files_fit_one_batch_receipt() {
        let sources: Vec<_> = (0..20_000).map(|i|
            PathBuf::from(format!(r"F:\selection-fixture\file-{i:06}.txt"))).collect();
        let intent = Intent::new(sources, r"C:\destination-fixture".into(), true).unwrap();
        let submit = intent.frame(SUBMIT_BATCH).unwrap();
        assert!(submit.len() > LEGACY_LIMIT && submit.len() <= LIMIT);
        assert_eq!(take_word(&mut &submit[8..12]).unwrap(), SUBMIT_BATCH);
        let mut preparing = header(State::Preparing as u32);
        put_text(&mut preparing, "".encode_utf16()).unwrap();
        preparing.extend(0u32.to_le_bytes());
        assert_eq!(parse_reply(&preparing, Some(&intent)).unwrap().state, State::Preparing);
    }
}
