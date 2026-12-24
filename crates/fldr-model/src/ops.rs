use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::undo::UndoStack;

pub struct ClipboardState {
    /// When present, paths are members of this read-only archive.
    pub archive_source: Option<PathBuf>,
    pub paths: Arc<Vec<PathBuf>>,
    /// Optional destination names, parallel to `paths`.
    /// Used when the source path's real filename is not the user-visible name
    /// (Windows recycle bin `$R...` payloads).
    pub target_names: Option<Vec<OsString>>,
    pub is_cut: bool,
    #[cfg(windows)]
    pub system_sequence: Option<u32>,
    /// Set when the paths come from a remote tab (remote-relative paths, not local).
    /// `None` = local filesystem paths.
    pub remote_id: Option<String>,
}

/// How to handle a destination file that already exists when pasting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// Replace the existing file/folder.
    Overwrite,
    /// Leave the existing file untouched; don't paste the source.
    Skip,
    /// Paste under an auto-generated unique name ("name (1)").
    Rename,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    Copy,
    Move,
}

/// Where a transfer was initiated from. Drives toast wording and per-origin
/// behavior (e.g. cleaning up temp files extracted for an external drop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferOrigin {
    Paste,
    /// Paste of files *cut in another app* (Explorer): on success,
    /// `Performed DropEffect = MOVE` is written back so the source clears its
    /// cut state.
    PasteExternalCut,
    DndInternal,
    DndInternalRightButton,
    DndExternal,
    Menu,
    Undo,
}

/// Conflict handling for an entire transfer. `Ask` holds the transfer and opens
/// the conflict dialog; the rest execute immediately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictPolicy {
    Ask,
    OverwriteAll,
    SkipAll,
    RenameAll,
    /// One [`Resolution`] per conflict, parallel to
    /// [`TransferConflictState::conflicts`].
    PerItem(Vec<Resolution>),
}

/// A single source→destination transfer of one or more files, with all the
/// context needed to validate, resolve conflicts, and execute it.
#[derive(Debug, Clone)]
pub struct TransferRequest {
    pub sources: Vec<PathBuf>,
    /// Optional destination names, parallel to `sources`.
    pub target_names: Option<Vec<OsString>>,
    pub dest: PathBuf,
    pub kind: TransferKind,
    pub policy: ConflictPolicy,
    pub origin: TransferOrigin,
}

/// One name collision at the destination, with enough detail for the dialog
/// (sizes/dates are stat'ed once at detection time, not in the render loop).
#[derive(Debug, Clone)]
pub struct ConflictItem {
    pub source: PathBuf,
    /// Name the incoming item should have under the destination.
    pub target_name: OsString,
    /// The pre-existing entry at the destination that `source` collides with.
    pub existing: PathBuf,
    pub is_dir: bool,
    pub src_size: Option<u64>,
    pub src_modified: Option<std::time::SystemTime>,
    pub dst_size: Option<u64>,
    pub dst_modified: Option<std::time::SystemTime>,
}

/// Pending transfer that collided with existing names at the destination. While
/// this is `Some`, the conflict dialog is shown and the transfer is held until
/// the user picks a policy (or cancels).
pub struct TransferConflictState {
    pub request: TransferRequest,
    pub conflicts: Vec<ConflictItem>,
    /// Sources with no collision plus their destination names.
    pub clean: Vec<(PathBuf, OsString)>,
    /// `Some` while the dialog is in "decide one by one" mode: the pending
    /// choice for each conflict, parallel to `conflicts`.
    pub per_item: Option<Vec<Resolution>>,
    /// Keyboard-highlighted footer action. `0` is the safe default action.
    pub selected_action: usize,
}

/// Typed cause of a per-item failure. The UI translates each variant
/// (`op_error_text`); core never bakes user-facing prose into errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpErrorKind {
    UnsupportedEntry(String),
    UnsafeReplacement,
    OwnershipUnknown,
    SourceChanged,
    /// Source or destination no longer exists.
    Gone,
    /// The target filesystem does not expose an OS trash/recycle bin.
    TrashUnsupported,
    PermissionDenied,
    /// Locked by another process (sharing/lock violation).
    InUse,
    DiskFull,
    PathTooLong,
    NetworkUnreachable,
    /// The destination already exists (e.g. restoring over a recreated file).
    AlreadyExists,
    /// Copying/moving a folder into itself.
    SelfNested,
    /// Overwriting a file with itself.
    SelfOverwrite,
    /// The existing destination could not be recycled before replacing it.
    ReplaceFailed(String),
    /// A move copied the file but could not remove the source.
    SourceNotRemoved(String),
    /// Pre-flight free-space check failed (values pre-formatted, e.g. "1.2 GB").
    NotEnoughSpace {
        needed: String,
        free: String,
    },
    /// The engine aborted after too many identical consecutive failures.
    RepeatedAbort,
    /// The whole operation was cancelled by the user.
    Cancelled,
    /// Fallback: OS detail or an already-localized message.
    Msg(String),
}

/// A per-item failure surfaced to the user as its own toast.
#[derive(Debug, Clone)]
pub struct OpError {
    pub path: PathBuf,
    pub kind: OpErrorKind,
}

// Log-only formatting (tracing); user-facing text comes from the UI translator.
impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = self.path.file_name().map_or_else(
            || self.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        write!(f, "{name}: {:?}", self.kind)
    }
}

/// Outcome of an executed transfer. `completed` holds the *real* src→dst pairs
/// (post conflict-resolution) for reporting. Only `reversible` authorizes an
/// application inverse; native merge/replacement callbacks provide no such proof.
#[derive(Debug, Clone, Default)]
pub struct TransferReport {
    /// Historical status only. No new filesystem activity was reported.
    pub recovery_notice: Option<String>,
    /// Lab recovery record to acknowledge after normal UI completion.
    #[cfg(feature = "external-transfer-lab")]
    pub external_copy_receipt: Option<PathBuf>,
    /// Windows clipboard generation captured when a native paste was submitted.
    /// Completion must not consume clipboard content installed during the transfer.
    pub clipboard_sequence: Option<u32>,
    /// A copy was created, but removing the original was not proven safe.
    pub sources_retained: Vec<(PathBuf, PathBuf)>,
    pub reversible: Vec<crate::undo::TransferUndo>,
    pub completed: Vec<(PathBuf, PathBuf)>,
    pub skipped: Vec<PathBuf>,
    pub errors: Vec<OpError>,
    pub cancelled: bool,
}

impl TransferReport {
    pub fn fully_completed_sources(&self, sources: &[PathBuf]) -> bool {
        if sources.is_empty() || !self.errors.is_empty() || !self.skipped.is_empty()
            || !self.sources_retained.is_empty() || self.cancelled
            || self.completed.len() != sources.len()
        {
            return false;
        }
        let mut counts = std::collections::HashMap::with_capacity(sources.len());
        for source in sources { *counts.entry(source).or_insert(0usize) += 1; }
        self.completed.iter().all(|(source, _)| {
            let Some(count) = counts.get_mut(source) else { return false; };
            if *count == 0 { return false; }
            *count -= 1;
            true
        })
    }
}

#[cfg(test)]
mod transfer_report_tests {
    use super::*;

    #[test]
    fn cut_consumption_requires_every_source_and_no_incomplete_outcomes() {
        let sources = vec![PathBuf::from("first"), PathBuf::from("second")];
        let mut report = TransferReport::default();
        report.completed.push((sources[0].clone(), "out/first".into()));
        assert!(!report.fully_completed_sources(&sources));
        report.completed.push((sources[1].clone(), "out/second".into()));
        assert!(report.fully_completed_sources(&sources));
        report.cancelled = true;
        assert!(!report.fully_completed_sources(&sources));
        report.cancelled = false;
        report.skipped.push("child".into());
        assert!(!report.fully_completed_sources(&sources));
        report.skipped.clear();
        report.errors.push(OpError { path: "child".into(), kind: OpErrorKind::PermissionDenied });
        assert!(!report.fully_completed_sources(&sources));
        report.errors.clear();
        report.sources_retained.push(("first".into(), "out/first".into()));
        assert!(!report.fully_completed_sources(&sources));
        report.sources_retained.clear();
        assert!(!report.fully_completed_sources(&[sources[0].clone(), sources[0].clone()]));
        assert!(!report.fully_completed_sources(&[]));
    }
}

/// Extra state belongs only to archive rows. The ordinary transfer counters
/// keep their existing meaning for all other operations.
pub struct ExtractionStatus {
    pub archive: String,
    pub preparing: bool,
    pub files_known: bool,
    pub bytes_known: bool,
    last_activity: std::time::Instant,
    pub idle_seconds: u64,
}

impl ExtractionStatus {
    /// Advisory only. A slow decoder or disk may still be working.
    pub const fn stalled(&self) -> bool {
        self.idle_seconds >= 15
    }

    /// Returns true only when first crossing the reporting threshold.
    pub fn tick(&mut self, now: std::time::Instant) -> bool {
        let was_stalled = self.stalled();
        self.idle_seconds = now.saturating_duration_since(self.last_activity).as_secs();
        !was_stalled && self.stalled()
    }
}

pub struct OpState {
    pub extraction: Option<Box<ExtractionStatus>>,
    /// Presentation only: Shell Copy/Move already has a native progress window.
    pub auto_show_popup: bool,
    pub done: u64,
    pub total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current_file: PathBuf,
    /// Short verb for the status bar ("Copiando", "Moviendo", "Eliminando"…).
    pub label: String,
    /// Set to request cancellation; the worker checks it per file and per chunk.
    pub cancel: Arc<AtomicBool>,
    /// Wall-clock start used by the transfer UI to derive a stable average
    /// throughput and ETA without coupling presentation state to the engine.
    pub started_at: std::time::Instant,
}

impl OpState {
    /// A progress snapshot is emitted only for work actually performed.
    /// Timer events never reset the activity clock or move the bar.
    pub fn extraction_progress(
        &mut self,
        archive: String,
        preparing: bool,
        files: (u64, Option<u64>),
        bytes: (u64, Option<u64>),
        current_file: PathBuf,
    ) {
        let Some(status) = self.extraction.as_mut() else { return };
        status.archive = archive;
        status.preparing = preparing;
        status.files_known = files.1.is_some();
        status.bytes_known = bytes.1.is_some();
        status.last_activity = std::time::Instant::now();
        status.idle_seconds = 0;
        self.done = files.0;
        self.total = files.1.unwrap_or_default();
        self.bytes_done = bytes.0;
        self.bytes_total = bytes.1.unwrap_or_default();
        self.current_file = current_file;
    }
}

pub struct OperationManager {
    /// A brief terminal notice lives outside the queue so finished work
    /// cannot keep a window open or block a second extraction.
    pub extraction_notice: Option<crate::overlay::Toast>,
    pub recovery_notices: Vec<String>,
    pub undo_stack: UndoStack,
    pub clipboard: Option<ClipboardState>,
    pub active_ops: HashMap<u64, OpState>,
    op_id_counter: Arc<AtomicU64>,
}

impl Default for OperationManager {
    fn default() -> Self {
        Self {
            extraction_notice: None,
            recovery_notices: Vec::new(),
            undo_stack: UndoStack::default(),
            clipboard: None,
            active_ops: HashMap::new(),
            op_id_counter: Arc::new(AtomicU64::new(1)),
        }
    }
}

impl OperationManager {
    /// Explicit panel access and cloud visibility override automatic local UI.
    /// Filtering visibility never filters the operation rows or their progress.
    pub fn transfer_popup_visible(&self, explicitly_open: bool, visible_cloud: bool) -> bool {
        explicitly_open || visible_cloud || self.extraction_notice.is_some()
            || self.active_ops.values().any(|op| op.auto_show_popup)
    }
    pub fn next_op_id(&self) -> u64 {
        self.op_id_counter.fetch_add(1, Ordering::Relaxed)
    }

    /// Register a new background operation with a status-bar label; returns the
    /// op ID and the cancellation flag to hand to the worker.
    pub fn start_op_labeled(&mut self, count: usize, label: String) -> (u64, Arc<AtomicBool>) {
        self.start_op(count, label, None)
    }

    pub fn start_extraction(&mut self, archive: String) -> (u64, Arc<AtomicBool>) {
        self.extraction_notice = None;
        self.start_op(0, String::new(), Some(Box::new(ExtractionStatus {
            archive,
            preparing: true,
            files_known: false,
            bytes_known: false,
            last_activity: std::time::Instant::now(),
            idle_seconds: 0,
        })))
    }

    fn start_op(
        &mut self, count: usize, label: String, extraction: Option<Box<ExtractionStatus>>,
    ) -> (u64, Arc<AtomicBool>) {
        let op_id = self.next_op_id();
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_ops.insert(
            op_id,
            OpState {
                extraction,
                auto_show_popup: true,
                done: 0,
                total: count as u64,
                bytes_done: 0,
                bytes_total: 0,
                current_file: PathBuf::new(),
                label,
                cancel: cancel.clone(),
                started_at: std::time::Instant::now(),
            },
        );
        (op_id, cancel)
    }
}

#[cfg(test)]
mod transfer_popup_tests {
    use super::*;

    #[test]
    fn extraction_ticks_never_change_work_or_trigger_cancellation() {
        use std::time::Duration;
        let mut manager = OperationManager::default();
        let (id, cancel) = manager.start_extraction("Inkscape".into());
        let op = manager.active_ops.get_mut(&id).unwrap();
        assert_eq!((op.done, op.total), (0, 0));
        let status = op.extraction.as_mut().unwrap();
        assert!(status.preparing && !status.files_known && !status.bytes_known);
        let start = status.last_activity;
        assert!(!status.tick(start + Duration::from_secs(14)));
        assert!(status.tick(start + Duration::from_secs(15)));
        assert!(!status.tick(start + Duration::from_secs(300)));
        assert!(!cancel.load(Ordering::Relaxed));
        op.extraction_progress("Inkscape".into(), false, (2, Some(50)), (2048, None), "file".into());
        let status = op.extraction.as_ref().unwrap();
        assert!(!status.preparing && status.files_known && !status.bytes_known && !status.stalled());
        assert_eq!((op.done, op.total, op.bytes_done), (2, 50, 2048));
        assert_eq!(op.current_file, PathBuf::from("file"));
        cancel.store(true, Ordering::Relaxed);
        op.extraction_progress("next".into(), true, (2, None), (2048, None), PathBuf::new());
        assert!(op.cancel.load(Ordering::Relaxed));
        assert_eq!(op.extraction.as_ref().unwrap().archive, "next");
    }

    #[test]
    fn extraction_notice_is_not_active_work() {
        let mut manager = OperationManager::default();
        manager.extraction_notice = Some(crate::overlay::Toast::new(
            "Done".into(), crate::overlay::ToastKind::Info,
        ));
        assert!(manager.active_ops.is_empty());
        assert!(manager.transfer_popup_visible(false, false));
        let (id, _) = manager.start_extraction("next".into());
        assert!(manager.extraction_notice.is_none());
        manager.active_ops.remove(&id);
        assert!(!manager.transfer_popup_visible(false, false));
    }

    #[test]
    fn native_only_is_hidden_until_manual_open_without_losing_tracking() {
        let mut manager = OperationManager::default();
        let (id, cancel) = manager.start_op_labeled(0, "Copy".into());
        manager.active_ops.get_mut(&id).unwrap().auto_show_popup = false;
        assert!(!manager.transfer_popup_visible(false, false));
        assert!(manager.transfer_popup_visible(true, false));
        let op = manager.active_ops.get_mut(&id).unwrap();
        op.done = 37;
        op.total = 100;
        assert!(Arc::ptr_eq(&op.cancel, &cancel));
        assert_eq!((op.done, op.total), (37, 100));
        assert!(!manager.transfer_popup_visible(false, false));
        manager.active_ops.remove(&id);
        assert!(!manager.transfer_popup_visible(false, false));
    }

    #[test]
    fn other_local_and_cloud_operations_keep_their_visibility() {
        let mut manager = OperationManager::default();
        assert!(!manager.transfer_popup_visible(false, false));
        assert!(manager.transfer_popup_visible(false, true));
        let (native, _) = manager.start_op_labeled(0, "Move".into());
        manager.active_ops.get_mut(&native).unwrap().auto_show_popup = false;
        let (other, _) = manager.start_op_labeled(1, "Delete".into());
        assert!(manager.transfer_popup_visible(false, false));
        manager.active_ops.remove(&other);
        assert!(!manager.transfer_popup_visible(false, false));
        assert!(manager.transfer_popup_visible(false, true));
    }
}
