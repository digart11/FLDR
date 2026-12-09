//! Opt-in Windows Shell routing experiment. This module has no production caller.
//! A Shell result describes the batch. It never authorizes source-side deletion,
//! a per-item state update, or retrying a drop that may have been dispatched.
#![allow(non_snake_case)] // COM interface method names

use std::{
    cell::Cell,
    fs, io,
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
    rc::Rc,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::Duration,
};
use windows::{
    core::{implement, Error, Interface, Ref, Result, BOOL, HRESULT, PCWSTR},
    Win32::{
        Foundation::{
            CloseHandle, DRAGDROP_S_CANCEL, DV_E_FORMATETC, ERROR_BROKEN_PIPE, ERROR_CANCELLED,
            E_INVALIDARG, E_OUTOFMEMORY, E_UNEXPECTED, HANDLE, HWND, POINTL, RPC_E_DISCONNECTED,
            RPC_E_SERVER_DIED, RPC_E_SERVER_DIED_DNE, S_OK,
        },
        Storage::FileSystem::{GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT},
        System::{
            Com::{
                CoTaskMemFree, CoWaitForMultipleHandles, IAdviseSink, IBindCtx, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, COWAIT_DEFAULT, DVASPECT_CONTENT,
                FORMATETC, STGMEDIUM, TYMED_HGLOBAL,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
            Ole::{
                IDropTarget, OleInitialize, OleUninitialize, ReleaseStgMedium, DROPEFFECT,
                DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE,
            },
            SystemServices::{MK_CONTROL, MK_LBUTTON, MK_SHIFT},
            Threading::{CreateEventW, SetEvent},
        },
        UI::Shell::{
            Common::ITEMIDLIST, IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl,
            ILFindLastID, IShellFolder, SHCreateDataObject, SHGetDesktopFolder, SHParseDisplayName,
            CFSTR_LOGICALPERFORMEDDROPEFFECT, CFSTR_PASTESUCCEEDED, CFSTR_PERFORMEDDROPEFFECT,
            CFSTR_PREFERREDDROPEFFECT,
        },
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferKind {
    Copy,
    Move,
}

impl TransferKind {
    fn effect(self) -> DROPEFFECT {
        match self {
            Self::Copy => DROPEFFECT_COPY,
            Self::Move => DROPEFFECT_MOVE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownReason {
    MissingOrConflictingFeedback,
    PostDispatchError,
    CallbackTimeout,
    CallbackDisconnected,
    /// The source would have to remove originals to finish the requested move.
    SourceCleanupRequired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The target was never called via Drop. A caller may choose its usual route.
    NotDispatched(HRESULT),
    /// A successful aggregate report. The Shell has not supplied per-item results.
    Reported(TransferKind),
    Cancelled,
    IncompleteOrFailed(HRESULT),
    Unknown(UnknownReason),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Effects {
    pub physical: Option<u32>,
    pub logical: Option<u32>,
    /// Observation only. This experimental route never performs delete-on-paste.
    pub paste_succeeded: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferReport {
    pub outcome: Outcome,
    pub drop_status: Option<HRESULT>,
    pub drop_effect: Option<u32>,
    pub async_result: Option<(HRESULT, u32)>,
    pub effects: Effects,
}

#[derive(Debug)]
pub struct TransferRequest {
    pub sources: Vec<PathBuf>,
    pub destination: PathBuf,
    pub kind: TransferKind,
    /// Max wait for a negotiated callback after Drop returns. This does not
    /// interrupt a target's synchronous Drop call or cancel its work.
    pub callback_timeout: Duration,
}

/// Poll or wait for the sole report. Dropping this receiver never restarts or
/// cancels work, and does not end the worker's COM apartment prematurely.
pub struct TransferJob(Receiver<TransferReport>);

impl TransferJob {
    pub fn try_report(&self) -> std::result::Result<Option<TransferReport>, mpsc::RecvError> {
        match self.0.try_recv() {
            Ok(report) => Ok(Some(report)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(mpsc::RecvError),
        }
    }
}

/// Moves the request to a dedicated OLE STA. No COM object crosses into the UI
/// thread. A single worker has one dispatch site and never falls back or retries.
pub fn start(request: TransferRequest) -> io::Result<TransferJob> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("shell-transfer-lab".into())
        .spawn(move || {
            if let Err(error) = transfer(request, &sender) {
                let _ = sender.send(TransferReport {
                    outcome: Outcome::NotDispatched(error.code()),
                    drop_status: None,
                    drop_effect: None,
                    async_result: None,
                    effects: Effects::default(),
                });
            }
        })?;
    Ok(TransferJob(receiver))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Callback {
    Idle,
    Running,
    Ended(HRESULT, u32),
}

#[derive(Clone, Copy)]
struct Feedback {
    enabled: bool,
    armed: bool,
    callback: Callback,
    effects: Effects,
}

impl Default for Feedback {
    fn default() -> Self {
        Self {
            enabled: false,
            armed: false,
            callback: Callback::Idle,
            effects: Effects::default(),
        }
    }
}

struct Formats {
    preferred: u16,
    performed: u16,
    logical: u16,
    paste: u16,
}

impl Formats {
    fn register() -> Result<Self> {
        fn get(name: PCWSTR) -> Result<u16> {
            let format = unsafe { RegisterClipboardFormatW(name) } as u16;
            if format == 0 {
                Err(Error::from_win32())
            } else {
                Ok(format)
            }
        }
        Ok(Self {
            preferred: get(CFSTR_PREFERREDDROPEFFECT)?,
            performed: get(CFSTR_PERFORMEDDROPEFFECT)?,
            logical: get(CFSTR_LOGICALPERFORMEDDROPEFFECT)?,
            paste: get(CFSTR_PASTESUCCEEDED)?,
        })
    }

    fn effect_slot<'a>(
        &self,
        effects: &'a mut Effects,
        format: u16,
    ) -> Option<&'a mut Option<u32>> {
        if format == self.performed {
            Some(&mut effects.physical)
        } else if format == self.logical {
            Some(&mut effects.logical)
        } else if format == self.paste {
            Some(&mut effects.paste_succeeded)
        } else {
            None
        }
    }
}

fn effect_format(format: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: format,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn effect_medium(value: u32) -> Result<STGMEDIUM> {
    let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, size_of::<u32>())? };
    let mut medium = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    medium.u.hGlobal = handle;
    let data = unsafe { GlobalLock(handle) }.cast::<u32>();
    if data.is_null() {
        unsafe { ReleaseStgMedium(&mut medium) };
        return Err(Error::from(E_OUTOFMEMORY));
    }
    unsafe {
        data.write_unaligned(value);
        let _ = GlobalUnlock(handle);
    }
    Ok(medium)
}

fn read_effect(format: &FORMATETC, medium: &STGMEDIUM) -> Result<u32> {
    if format.dwAspect != DVASPECT_CONTENT.0
        || format.lindex != -1
        || format.tymed & TYMED_HGLOBAL.0 as u32 == 0
        || medium.tymed != TYMED_HGLOBAL.0 as u32
    {
        return Err(Error::from(DV_E_FORMATETC));
    }
    let handle = unsafe { medium.u.hGlobal };
    if handle.is_invalid() || unsafe { GlobalSize(handle) } < size_of::<u32>() {
        return Err(Error::from(DV_E_FORMATETC));
    }
    let data = unsafe { GlobalLock(handle) }.cast::<u32>();
    if data.is_null() {
        return Err(Error::from_win32());
    }
    unsafe {
        let value = data.read_unaligned();
        let _ = GlobalUnlock(handle);
        Ok(value)
    }
}

// The delegate and the state are apartment-bound. An external target must
// use COM's STA proxy rather than accessing this object directly on a worker.
#[implement(IDataObject, IDataObjectAsyncCapability, Agile = false)]
struct TransferData {
    inner: IDataObject,
    formats: Formats,
    feedback: Rc<Cell<Feedback>>,
    finished: Rc<Signal>,
}

impl Drop for TransferData {
    fn drop(&mut self) {
        // A target can release its last proxy without calling EndOperation.
        // Either event lets a timed-out source apartment finish naturally.
        let _ = unsafe { SetEvent(self.finished.0) };
    }
}
impl IDataObject_Impl for TransferData_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        let request = unsafe { format.as_ref() }.ok_or_else(|| Error::from(E_INVALIDARG))?;
        let mut feedback = self.feedback.get();
        if let Some(slot) = self
            .formats
            .effect_slot(&mut feedback.effects, request.cfFormat)
        {
            if request.dwAspect != DVASPECT_CONTENT.0
                || request.lindex != -1
                || request.tymed & TYMED_HGLOBAL.0 as u32 == 0
            {
                return Err(Error::from(DV_E_FORMATETC));
            }
            return effect_medium(slot.ok_or_else(|| Error::from(DV_E_FORMATETC))?);
        }
        unsafe { self.inner.GetData(format) }
    }

    fn GetDataHere(&self, format: *const FORMATETC, medium: *mut STGMEDIUM) -> Result<()> {
        unsafe { self.inner.GetDataHere(format, medium) }
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        let Some(request) = (unsafe { format.as_ref() }) else {
            return E_INVALIDARG;
        };
        let mut feedback = self.feedback.get();
        if let Some(slot) = self
            .formats
            .effect_slot(&mut feedback.effects, request.cfFormat)
        {
            if slot.is_some()
                && request.dwAspect == DVASPECT_CONTENT.0
                && request.lindex == -1
                && request.tymed & TYMED_HGLOBAL.0 as u32 != 0
            {
                return S_OK;
            }
            return DV_E_FORMATETC;
        }
        unsafe { self.inner.QueryGetData(format) }
    }

    fn GetCanonicalFormatEtc(&self, input: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        unsafe { self.inner.GetCanonicalFormatEtc(input, output) }
    }

    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> Result<()> {
        let request = unsafe { format.as_ref() }.ok_or_else(|| Error::from(E_INVALIDARG))?;
        let mut feedback = self.feedback.get();
        if let Some(slot) = self
            .formats
            .effect_slot(&mut feedback.effects, request.cfFormat)
        {
            if matches!(feedback.callback, Callback::Ended(..)) {
                return Err(Error::from(E_UNEXPECTED));
            }
            let provided = unsafe { medium.as_ref() }.ok_or_else(|| Error::from(E_INVALIDARG))?;
            *slot = Some(read_effect(request, provided)?);
            self.feedback.set(feedback);
            // Do not delegate these formats: a source-side Paste Succeeded
            // handler can remove files. Here the values are observations only.
            if release.as_bool() {
                unsafe { ReleaseStgMedium(medium.cast_mut()) };
            }
            return Ok(());
        }
        unsafe { self.inner.SetData(format, medium, release.as_bool()) }
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        unsafe { self.inner.EnumFormatEtc(direction) }
    }

    fn DAdvise(
        &self,
        format: *const FORMATETC,
        flags: u32,
        sink: Ref<'_, IAdviseSink>,
    ) -> Result<u32> {
        unsafe { self.inner.DAdvise(format, flags, sink.as_ref()) }
    }

    fn DUnadvise(&self, connection: u32) -> Result<()> {
        unsafe { self.inner.DUnadvise(connection) }
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        unsafe { self.inner.EnumDAdvise() }
    }
}

impl IDataObjectAsyncCapability_Impl for TransferData_Impl {
    fn SetAsyncMode(&self, enabled: BOOL) -> Result<()> {
        let mut feedback = self.feedback.get();
        if feedback.callback != Callback::Idle {
            return Err(Error::from(E_UNEXPECTED));
        }
        feedback.enabled = enabled.as_bool();
        self.feedback.set(feedback);
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.feedback.get().enabled.into())
    }

    fn StartOperation(&self, _: Ref<'_, IBindCtx>) -> Result<()> {
        let mut feedback = self.feedback.get();
        if !feedback.enabled || !feedback.armed || feedback.callback != Callback::Idle {
            return Err(Error::from(E_UNEXPECTED));
        }
        feedback.callback = Callback::Running;
        self.feedback.set(feedback);
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok((self.feedback.get().callback == Callback::Running).into())
    }

    fn EndOperation(&self, result: HRESULT, _: Ref<'_, IBindCtx>, effect: u32) -> Result<()> {
        let mut feedback = self.feedback.get();
        if feedback.callback != Callback::Running {
            return Err(Error::from(E_UNEXPECTED));
        }
        feedback.callback = Callback::Ended(result, effect);
        self.feedback.set(feedback);
        unsafe { SetEvent(self.finished.0) }
    }
}

struct OleApartment;

impl OleApartment {
    fn enter() -> Result<Self> {
        unsafe { OleInitialize(None)? };
        Ok(Self)
    }
}

impl Drop for OleApartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

struct Pidl(*mut ITEMIDLIST);

impl Pidl {
    fn parse(path: &Path) -> Result<Self> {
        let mut value = Self(null_mut());
        let wide = wide_path(path)?;
        unsafe {
            SHParseDisplayName(
                PCWSTR(wide.as_ptr()),
                None::<&IBindCtx>,
                &mut value.0,
                0,
                None,
            )?
        };
        if value.0.is_null() {
            return Err(Error::from(E_UNEXPECTED));
        }
        Ok(value)
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

fn wide_path(path: &Path) -> Result<Vec<u16>> {
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(Error::from(E_INVALIDARG));
    }
    wide.push(0);
    Ok(wide)
}

fn local_path(path: &Path) -> Result<PathBuf> {
    let invalid = || Error::from(E_INVALIDARG);
    if !path.is_absolute()
        || !matches!(path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(invalid());
    }
    let root = path.ancestors().last().ok_or_else(invalid)?;
    let root = wide_path(root)?;
    // Win32 DRIVE_REMOVABLE (2) and DRIVE_FIXED (3). Restrict the experiment
    // to ordinary drive-letter filesystem paths.
    if !matches!(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) }, 2 | 3) {
        return Err(invalid());
    }
    for entry in path.ancestors() {
        let meta = fs::symlink_metadata(entry).map_err(|_| invalid())?;
        // FILE_ATTRIBUTE_REPARSE_POINT, which also covers junctions.
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(invalid());
        }
    }
    fs::canonicalize(path).map_err(|_| invalid())
}

fn prepare_data(request: &TransferRequest, formats: &Formats) -> Result<(Pidl, IDataObject)> {
    let invalid = || Error::from(E_INVALIDARG);
    let first = request.sources.first().ok_or_else(invalid)?;
    let parent = first.parent().ok_or_else(invalid)?;
    let canonical_parent = local_path(parent)?;
    let canonical_destination = local_path(&request.destination)?;
    if canonical_parent == canonical_destination || !request.destination.is_dir() {
        return Err(invalid());
    }
    let mut canonical_sources = Vec::with_capacity(request.sources.len());
    for path in &request.sources {
        let canonical = local_path(path)?;
        if path.parent() != Some(parent)
            || canonical_sources.contains(&canonical)
            || canonical_destination.starts_with(&canonical)
        {
            return Err(invalid());
        }
        canonical_sources.push(canonical);
    }
    let target = Pidl::parse(&request.destination)?;
    let parent_id = Pidl::parse(parent)?;
    let sources: Vec<_> = request
        .sources
        .iter()
        .map(|path| Pidl::parse(path))
        .collect::<Result<_>>()?;
    let children: Vec<_> = sources
        .iter()
        .map(|pidl| unsafe { ILFindLastID(pidl.0).cast_const() })
        .collect();
    let data: IDataObject =
        unsafe { SHCreateDataObject(Some(parent_id.0), Some(&children), None::<&IDataObject>)? };
    let mut medium = effect_medium(request.kind.effect().0)?;
    let result = unsafe { data.SetData(&effect_format(formats.preferred), &medium, true) };
    if result.is_err() {
        unsafe { ReleaseStgMedium(&mut medium) };
    }
    result?;
    Ok((target, data))
}

struct Signal(HANDLE);

impl Signal {
    fn new() -> Result<Self> {
        unsafe { CreateEventW(None, true, false, PCWSTR::null()).map(Self) }
    }
}
impl Drop for Signal {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn await_callback(feedback: &Cell<Feedback>, finished: &Signal, limit: Duration) {
    if feedback.get().callback != Callback::Running {
        return;
    }
    let millis = limit.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    // A COM-aware wait dispatches cross-apartment callbacks on this STA.
    let _ = unsafe { CoWaitForMultipleHandles(COWAIT_DEFAULT.0 as u32, millis, &[finished.0]) };
}
fn transfer(request: TransferRequest, sender: &mpsc::Sender<TransferReport>) -> Result<()> {
    let _apartment = OleApartment::enter()?;
    let formats = Formats::register()?;
    let (destination, inner) = prepare_data(&request, &formats)?;
    let desktop = unsafe { SHGetDesktopFolder()? };
    let folder: IShellFolder = unsafe { desktop.BindToObject(destination.0, None::<&IBindCtx>)? };
    let target: IDropTarget = unsafe { folder.CreateViewObject(HWND(null_mut()))? };
    let shared = Rc::new(Cell::new(Feedback::default()));
    let finished = Rc::new(Signal::new()?);
    let data: IDataObject = TransferData {
        inner,
        formats,
        feedback: Rc::clone(&shared),
        finished: Rc::clone(&finished),
    }
    .into();
    let capability = data.cast::<IDataObjectAsyncCapability>()?;
    // This owned pair stays on the STA through callback completion or disconnect.
    unsafe { capability.SetAsyncMode(true)? };

    let modifiers = match request.kind {
        TransferKind::Copy => MK_CONTROL,
        TransferKind::Move => MK_SHIFT,
    };
    let point = POINTL::default();
    let mut effect = request.kind.effect();
    unsafe { target.DragEnter(&data, modifiers | MK_LBUTTON, point, &mut effect)? };
    if effect.0 & request.kind.effect().0 == 0 {
        let _ = unsafe { target.DragLeave() };
        return Err(Error::from(E_UNEXPECTED));
    }
    shared.set(Feedback {
        armed: true,
        effects: Effects::default(),
        ..shared.get()
    });

    // Preserve success HRESULTs such as DRAGDROP_S_CANCEL. From this call
    // onward fallback is unsafe even if the target fails or never reports back.
    let status = unsafe {
        (Interface::vtable(&target).Drop)(
            target.as_raw(),
            data.as_raw(),
            modifiers,
            point,
            &mut effect,
        )
    };
    drop(target);
    await_callback(&shared, &finished, request.callback_timeout);
    let feedback = shared.get();
    let async_result = match feedback.callback {
        Callback::Ended(code, physical) => Some((code, physical)),
        _ => None,
    };
    let _ = sender.send(TransferReport {
        outcome: classify(request.kind, status, effect.0, feedback),
        drop_status: Some(status),
        drop_effect: Some(effect.0),
        async_result,
        effects: feedback.effects,
    });
    if feedback.callback == Callback::Running {
        // Expiring the caller's wait is not cancellation. Give up our own
        // COM references, but keep servicing its marshaled target references
        // until the final callback or release. Never tear down a live source
        // while a target may still need to read it.
        drop(capability);
        drop(data);
        let _ =
            unsafe { CoWaitForMultipleHandles(COWAIT_DEFAULT.0 as u32, u32::MAX, &[finished.0]) };
    }
    Ok(())
}

fn classify(kind: TransferKind, status: HRESULT, drop_effect: u32, feedback: Feedback) -> Outcome {
    use UnknownReason::{
        CallbackDisconnected, CallbackTimeout, MissingOrConflictingFeedback, PostDispatchError,
        SourceCleanupRequired,
    };
    let effects = feedback.effects;
    if feedback.callback == Callback::Running {
        return Outcome::Unknown(CallbackTimeout);
    }
    let (callback_result, callback_effect) = match feedback.callback {
        Callback::Ended(result, effect) => (Some(result), Some(effect)),
        _ => (None, None),
    };
    if callback_result == Some(HRESULT::from_win32(ERROR_CANCELLED.0))
        || (callback_result.is_none() && matches!(status, DRAGDROP_S_CANCEL)
            || callback_result.is_none() && status == HRESULT::from_win32(ERROR_CANCELLED.0))
    {
        return Outcome::Cancelled;
    }
    if let Some(code) = callback_result {
        if code == HRESULT::from_win32(ERROR_BROKEN_PIPE.0)
            || matches!(
                code,
                RPC_E_DISCONNECTED | RPC_E_SERVER_DIED | RPC_E_SERVER_DIED_DNE
            )
        {
            return Outcome::Unknown(CallbackDisconnected);
        }
        if code.is_err() {
            return Outcome::IncompleteOrFailed(code);
        }
        if code != S_OK {
            return Outcome::Unknown(MissingOrConflictingFeedback);
        }
    }
    if status != S_OK {
        return Outcome::Unknown(PostDispatchError);
    }

    let expected = kind.effect().0;
    match kind {
        TransferKind::Copy
            if effects.logical == Some(expected)
                && effects.physical == Some(expected)
                && callback_effect.unwrap_or(drop_effect) == expected =>
        {
            Outcome::Reported(kind)
        }
        TransferKind::Move
            if effects.logical == Some(expected)
                && effects.physical == Some(DROPEFFECT_NONE.0)
                && callback_effect.unwrap_or(drop_effect) == DROPEFFECT_NONE.0 =>
        {
            Outcome::Reported(kind)
        }
        TransferKind::Move
            if drop_effect == DROPEFFECT_MOVE.0 && effects.physical == Some(DROPEFFECT_MOVE.0) =>
        {
            Outcome::Unknown(SourceCleanupRequired)
        }
        _ => Outcome::Unknown(MissingOrConflictingFeedback),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{E_FAIL, S_FALSE};

    fn ended(
        result: HRESULT,
        effect: DROPEFFECT,
        logical: Option<u32>,
        physical: Option<u32>,
    ) -> Feedback {
        Feedback {
            armed: true,
            enabled: true,
            callback: Callback::Ended(result, effect.0),
            effects: Effects {
                logical,
                physical,
                paste_succeeded: None,
            },
        }
    }

    #[test]
    fn only_coherent_whole_job_effects_are_reported() {
        let copy = ended(
            S_OK,
            DROPEFFECT_COPY,
            Some(DROPEFFECT_COPY.0),
            Some(DROPEFFECT_COPY.0),
        );
        assert_eq!(
            classify(TransferKind::Copy, S_OK, 0, copy),
            Outcome::Reported(TransferKind::Copy)
        );
        let moved = ended(
            S_OK,
            DROPEFFECT_NONE,
            Some(DROPEFFECT_MOVE.0),
            Some(DROPEFFECT_NONE.0),
        );
        assert_eq!(
            classify(TransferKind::Move, S_OK, 0, moved),
            Outcome::Reported(TransferKind::Move)
        );
        let false_success = ended(
            S_FALSE,
            DROPEFFECT_COPY,
            Some(DROPEFFECT_COPY.0),
            Some(DROPEFFECT_COPY.0),
        );
        assert_eq!(
            classify(TransferKind::Copy, S_OK, 0, false_success),
            Outcome::Unknown(UnknownReason::MissingOrConflictingFeedback)
        );
    }

    #[test]
    fn uncertain_drop_is_never_safe_to_replay_or_delete_sources() {
        let unknown = Outcome::Unknown(UnknownReason::MissingOrConflictingFeedback);
        assert_eq!(
            classify(TransferKind::Copy, S_OK, 0, Feedback::default()),
            unknown
        );
        let contradictory_move = Feedback {
            effects: Effects {
                physical: Some(DROPEFFECT_MOVE.0),
                logical: Some(DROPEFFECT_MOVE.0),
                paste_succeeded: Some(DROPEFFECT_MOVE.0),
            },
            ..Feedback::default()
        };
        assert_eq!(
            classify(TransferKind::Move, S_OK, 0, contradictory_move),
            unknown
        );
        assert_eq!(
            classify(
                TransferKind::Move,
                S_OK,
                DROPEFFECT_MOVE.0,
                contradictory_move
            ),
            Outcome::Unknown(UnknownReason::SourceCleanupRequired)
        );
        assert_eq!(
            classify(TransferKind::Copy, E_FAIL, 0, Feedback::default()),
            Outcome::Unknown(UnknownReason::PostDispatchError)
        );
    }

    #[test]
    fn terminal_failure_reports_do_not_imply_rollback() {
        let cancel = ended(
            HRESULT::from_win32(ERROR_CANCELLED.0),
            DROPEFFECT_NONE,
            None,
            None,
        );
        assert_eq!(
            classify(TransferKind::Copy, S_OK, 0, cancel),
            Outcome::Cancelled
        );
        assert_eq!(
            classify(
                TransferKind::Copy,
                DRAGDROP_S_CANCEL,
                0,
                Feedback::default()
            ),
            Outcome::Cancelled
        );
        let partial = ended(E_FAIL, DROPEFFECT_NONE, None, None);
        assert_eq!(
            classify(TransferKind::Copy, S_OK, 0, partial),
            Outcome::IncompleteOrFailed(E_FAIL)
        );
        let disconnected = ended(RPC_E_DISCONNECTED, DROPEFFECT_NONE, None, None);
        assert_eq!(
            classify(TransferKind::Move, S_OK, 0, disconnected),
            Outcome::Unknown(UnknownReason::CallbackDisconnected)
        );
        let pending = Feedback {
            callback: Callback::Running,
            ..Feedback::default()
        };
        assert_eq!(
            classify(TransferKind::Move, S_OK, 0, pending),
            Outcome::Unknown(UnknownReason::CallbackTimeout)
        );
    }

    #[test]
    fn com_data_object_accepts_one_callback_and_freezes_final_effects() -> Result<()> {
        let _sta = OleApartment::enter()?;
        let desktop = unsafe { SHGetDesktopFolder()? };
        let inner: IDataObject = unsafe { desktop.CreateViewObject(HWND(null_mut())) }
            .or_else(|_| unsafe { SHCreateDataObject(None, None, None::<&IDataObject>) })?;
        let formats = Formats::register()?;
        let performed = formats.performed;
        let shared = Rc::new(Cell::new(Feedback::default()));
        let finished = Rc::new(Signal::new()?);
        let data: IDataObject = TransferData {
            inner,
            formats,
            feedback: Rc::clone(&shared),
            finished: Rc::clone(&finished),
        }
        .into();
        let async_data = data.cast::<IDataObjectAsyncCapability>()?;
        assert!(!unsafe { async_data.GetAsyncMode()? }.as_bool());
        unsafe { async_data.SetAsyncMode(true)? };
        assert!(unsafe { async_data.StartOperation(None::<&IBindCtx>) }.is_err());
        shared.set(Feedback {
            armed: true,
            ..shared.get()
        });
        unsafe { async_data.StartOperation(None::<&IBindCtx>)? };
        assert!(unsafe { async_data.InOperation()? }.as_bool());
        assert!(unsafe { async_data.StartOperation(None::<&IBindCtx>) }.is_err());
        let mut medium = effect_medium(DROPEFFECT_NONE.0)?;
        let wrote = unsafe { data.SetData(&effect_format(performed), &medium, false) };
        unsafe { ReleaseStgMedium(&mut medium) };
        wrote?;
        unsafe { async_data.EndOperation(S_OK, None::<&IBindCtx>, DROPEFFECT_NONE.0)? };
        assert!(
            unsafe { async_data.EndOperation(E_FAIL, None::<&IBindCtx>, DROPEFFECT_MOVE.0) }
                .is_err()
        );
        assert!(!unsafe { async_data.InOperation()? }.as_bool());
        let mut late = effect_medium(DROPEFFECT_MOVE.0)?;
        let late_write = unsafe { data.SetData(&effect_format(performed), &late, false) };
        unsafe { ReleaseStgMedium(&mut late) };
        assert!(late_write.is_err());
        assert_eq!(shared.get().effects.physical, Some(DROPEFFECT_NONE.0));
        assert_eq!(
            shared.get().callback,
            Callback::Ended(S_OK, DROPEFFECT_NONE.0)
        );
        Ok(())
    }

    #[test]
    fn remaining_com_reference_keeps_the_timed_out_source_alive() -> Result<()> {
        use windows::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        let _sta = OleApartment::enter()?;
        let inner: IDataObject = unsafe { SHCreateDataObject(None, None, None::<&IDataObject>)? };
        let finished = Rc::new(Signal::new()?);
        let shared = Rc::new(Cell::new(Feedback {
            armed: true,
            ..Feedback::default()
        }));
        let data: IDataObject = TransferData {
            inner,
            formats: Formats::register()?,
            feedback: Rc::clone(&shared),
            finished: Rc::clone(&finished),
        }
        .into();
        let capability = data.cast::<IDataObjectAsyncCapability>()?;
        unsafe {
            capability.SetAsyncMode(true)?;
            capability.StartOperation(None::<&IBindCtx>)?;
        }
        let target_reference = data.clone();
        await_callback(&shared, &finished, Duration::ZERO);
        assert_eq!(shared.get().callback, Callback::Running);
        drop(capability);
        drop(data);
        assert_eq!(unsafe { WaitForSingleObject(finished.0, 0) }, WAIT_TIMEOUT);
        drop(target_reference);
        assert_eq!(unsafe { WaitForSingleObject(finished.0, 0) }, WAIT_OBJECT_0);
        Ok(())
    }
    #[test]
    fn sta_pump_delivers_a_marshaled_worker_callback() -> Result<()> {
        use windows::core::GUID;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, IGlobalInterfaceTable,
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        };
        const GLOBAL_INTERFACE_TABLE: GUID =
            GUID::from_u128(0x00000323_0000_0000_c000_000000000046);
        fn table() -> Result<IGlobalInterfaceTable> {
            unsafe { CoCreateInstance(&GLOBAL_INTERFACE_TABLE, None, CLSCTX_INPROC_SERVER) }
        }
        let _sta = OleApartment::enter()?;
        let inner: IDataObject = unsafe { SHCreateDataObject(None, None, None::<&IDataObject>)? };
        let formats = Formats::register()?;
        let logical = formats.logical;
        let shared = Rc::new(Cell::new(Feedback {
            armed: true,
            ..Feedback::default()
        }));
        let finished = Rc::new(Signal::new()?);
        let data: IDataObject = TransferData {
            inner,
            formats,
            feedback: Rc::clone(&shared),
            finished: Rc::clone(&finished),
        }
        .into();
        let async_data = data.cast::<IDataObjectAsyncCapability>()?;
        unsafe {
            async_data.SetAsyncMode(true)?;
            async_data.StartOperation(None::<&IBindCtx>)?;
        }
        let git = table()?;
        let cookie = unsafe { git.RegisterInterfaceInGlobal(&data, &IDataObject::IID)? };
        let worker = thread::spawn(move || -> Result<()> {
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
            struct Uninit;
            impl Drop for Uninit {
                fn drop(&mut self) {
                    unsafe { CoUninitialize() };
                }
            }
            let _com = Uninit;
            let mut raw = null_mut();
            unsafe { table()?.GetInterfaceFromGlobal(cookie, &IDataObject::IID, &mut raw)? };
            if raw.is_null() {
                return Err(Error::from(E_UNEXPECTED));
            }
            let target = unsafe { IDataObject::from_raw(raw) };
            let async_target = target.cast::<IDataObjectAsyncCapability>()?;
            let mut medium = effect_medium(DROPEFFECT_MOVE.0)?;
            let wrote = unsafe { target.SetData(&effect_format(logical), &medium, false) };
            unsafe { ReleaseStgMedium(&mut medium) };
            wrote?;
            unsafe { async_target.EndOperation(S_OK, None::<&IBindCtx>, DROPEFFECT_NONE.0) }
        });
        await_callback(&shared, &finished, Duration::from_secs(3));
        let feedback = shared.get();
        use std::os::windows::io::AsRawHandle;
        let worker_handle = HANDLE(worker.as_raw_handle());
        let wait =
            unsafe { CoWaitForMultipleHandles(COWAIT_DEFAULT.0 as u32, 3000, &[worker_handle]) };
        unsafe { git.RevokeInterfaceFromGlobal(cookie)? };
        wait?;
        worker.join().map_err(|_| Error::from(E_UNEXPECTED))??;
        assert_eq!(feedback.effects.logical, Some(DROPEFFECT_MOVE.0));
        assert_eq!(feedback.callback, Callback::Ended(S_OK, DROPEFFECT_NONE.0));
        Ok(())
    }
}
