use crate::app::App;
use fldr_core::fs::transfer::{self, TransferPair};
use fldr_model::layout_tree::{Tile, TileId};
use fldr_model::location::{is_network_root, network_server_root};
use fldr_model::ops::{
    ConflictPolicy, Resolution, TransferKind, TransferOrigin,
    TransferRequest,
};
#[cfg(not(windows))]
use fldr_model::ops::TransferConflictState;
use fldr_model::overlay::ToastKind;
use fldr_model::undo::UndoEntry;
use std::path::PathBuf;

/// Translate a typed per-item failure into user-facing text ("name: detail").
pub(crate) fn op_error_text(err: &fldr_model::ops::OpError) -> String {
    use fldr_model::ops::OpErrorKind as K;
    let detail = match &err.kind {
        K::UnsupportedEntry(detail) => format!("Unsupported entry: {detail}"),
        K::UnsafeReplacement => "Replace/merge requires safe transactional publication; existing destination preserved".into(),
        K::OwnershipUnknown => "Operation ownership could not be established; no inverse performed".into(),
        K::SourceChanged => "Source changed; destination may be incomplete and the source was retained".into(),
        K::Gone => rust_i18n::t!("op_err_gone").into_owned(),
        K::TrashUnsupported => rust_i18n::t!("op_err_trash_unsupported").into_owned(),
        K::PermissionDenied => rust_i18n::t!("op_err_permission_actionable").into_owned(),
        K::InUse => rust_i18n::t!("op_err_in_use").into_owned(),
        K::DiskFull => rust_i18n::t!("op_err_disk_full").into_owned(),
        K::PathTooLong => rust_i18n::t!("op_err_path_too_long").into_owned(),
        K::NetworkUnreachable => rust_i18n::t!("op_err_network").into_owned(),
        K::AlreadyExists => rust_i18n::t!("op_err_already_exists").into_owned(),
        K::SelfNested => rust_i18n::t!("op_err_self_nested").into_owned(),
        K::SelfOverwrite => rust_i18n::t!("op_err_self_overwrite").into_owned(),
        K::ReplaceFailed(d) => rust_i18n::t!("op_err_replace_failed", detail = d).into_owned(),
        K::SourceNotRemoved(d) => {
            rust_i18n::t!("op_err_source_not_removed", detail = d).into_owned()
        }
        K::NotEnoughSpace { needed, free } => {
            rust_i18n::t!("op_err_disk_space", needed = needed, free = free).into_owned()
        }
        K::RepeatedAbort => rust_i18n::t!("op_err_repeated_abort").into_owned(),
        K::Cancelled => rust_i18n::t!("op_cancelled").into_owned(),
        K::Msg(s) => s.clone(),
    };
    let name = err
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() {
        detail
    } else {
        format!("{name}: {detail}")
    }
}

/// Translate a typed filename-validation failure into user-facing text.
pub(crate) fn filename_error_text(err: &transfer::FilenameError) -> String {
    use fldr_core::fs::transfer::FilenameError as F;
    match err {
        F::Empty => rust_i18n::t!("filename_err_empty").into_owned(),
        F::InvalidChar(c) => {
            rust_i18n::t!("filename_err_invalid_char", ch = c.to_string()).into_owned()
        }
        F::TrailingDotOrSpace => rust_i18n::t!("filename_err_trailing").into_owned(),
        F::Reserved(name) => rust_i18n::t!("filename_err_reserved", name = name).into_owned(),
    }
}

pub(crate) fn rename_target_error(from: &std::path::Path, to: &std::path::Path) -> Option<String> {
    let name = to.file_name()?.to_string_lossy();
    if let Err(error) = transfer::validate_filename(&name) {
        return Some(filename_error_text(&error));
    }
    if to.symlink_metadata().is_ok() && !transfer::paths_equal_ci(from, to) {
        return Some(rust_i18n::t!("err_collision", name = name).to_string());
    }
    None
}

/// Only confirmed filesystem steps may move associations. A batch may use
/// its temporary name for landing only when it owns that exact path.
fn reconcile_rename(
    tags: &flume::Sender<fldr_core::fs::tag_db::TagDbCmd>,
    old: PathBuf,
    planned: &std::path::Path,
    actual: Option<PathBuf>,
    parking: bool,
) -> bool {
    let Some(new) = actual else { return false };
    let proceed = !parking || new == planned;
    let _ = tags.send(fldr_core::fs::tag_db::TagDbCmd::RenamePath { old, new });
    proceed
}

/// Ordered rename steps. First move blocked sources aside, then perform direct
/// renames and finally move each parked source into its destination.
struct BatchRenamePlan {
    steps: Vec<(PathBuf, PathBuf)>,
    parked: usize,
}

/// Preserve both Path equality (including separator normalization) and the
/// Windows case comparison in transfer::paths_equal_ci, without scanning the
/// entire selection and allocating lowercase strings for every comparison.
fn contains_path<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> impl Fn(&PathBuf) -> bool + 'a {
    let capacity = paths.size_hint().0;
    let mut exact = std::collections::HashSet::with_capacity(capacity);
    #[cfg(windows)]
    let mut folded = std::collections::HashSet::with_capacity(capacity);
    for path in paths {
        // Path equality can collapse distinct spellings (slash direction or
        // "." components). The case-insensitive comparison uses the raw spelling.
        #[cfg(windows)]
        folded.insert(path.to_string_lossy().to_lowercase());
        exact.insert(path);
    }
    move |path| {
        if exact.contains(path) {
            return true;
        }
        #[cfg(windows)]
        return folded.contains(&path.to_string_lossy().to_lowercase());
        #[cfg(not(windows))]
        false
    }
}

fn plan_batch_renames(pairs: &[(PathBuf, PathBuf)]) -> std::io::Result<BatchRenamePlan> {
    let moving = contains_path(pairs.iter().map(|(from, _)| from));
    let mut destinations = None;
    let mut parked = Vec::new();
    let mut direct = Vec::new();
    let mut first = Vec::new();
    for (index, (from, to)) in pairs.iter().enumerate() {
        if from == to {
            continue;
        }
        if moving(to) {
            // A free name can still be a planned output. Never use such a
            // name for parking, or treat an access error as proof of absence.
            let reserved = destinations.get_or_insert_with(|| {
                contains_path(pairs.iter().map(|(_, to)| to))
            });
            let mut n = index;
            let temp = loop {
                let candidate = from.with_file_name(format!(".fldr-rename-{n}.tmp"));
                if !reserved(&candidate) && !moving(&candidate) {
                    match candidate.symlink_metadata() {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => break candidate,
                        Err(error) => return Err(error),
                        Ok(_) => {}
                    }
                }
                n += pairs.len();
            };
            first.push((from.clone(), temp.clone()));
            parked.push((temp, to.clone()));
        } else {
            direct.push((from.clone(), to.clone()));
        }
    }
    Ok(BatchRenamePlan {
        parked: parked.len(),
        steps: first.into_iter().chain(direct).chain(parked).collect(),
    })
}

// Parking and landing runs are paired in the same order by plan_batch_renames.
// A failed park gives us no claim on that temporary path. It may already
// belong to someone else by the time the landing run begins.
async fn run_batch_steps<Job, Step: std::future::Future<Output = bool>>(
    jobs: Vec<Job>, parked: usize, mut rename: impl FnMut(Job, bool) -> Step,
) {
    let landing_start = jobs.len() - parked;
    let mut confirmed = Vec::<bool>::with_capacity(parked);
    for (index, job) in jobs.into_iter().enumerate() {
        if index >= landing_start && !confirmed[index - landing_start] {
            continue;
        }
        let parking = index < parked;
        let success = rename(job, parking).await;
        if parking {
            confirmed.push(success);
        }
    }
}

#[cfg(test)]
mod batch_plan_tests {
    use super::plan_batch_renames;

    #[test]
    fn failed_rename_keeps_tags_and_alternate_parking_blocks_landing() {
        use fldr_core::fs::tag_db::TagDbCmd;
        let (tx, rx) = flume::unbounded();
        assert!(!super::reconcile_rename(&tx, p("a"), &p("b"), None, false));
        assert!(rx.is_empty());
        for parking in [false, true] {
            assert_eq!(super::reconcile_rename(&tx, p("a"), &p("b"), Some(p("b2")), parking), !parking);
            assert!(matches!(rx.try_recv().unwrap(), TagDbCmd::RenamePath { old, new }
                if old == p("a") && new == p("b2")));
        }
    }
    use std::path::PathBuf;

    fn p(name: &str) -> PathBuf {
        PathBuf::from("dir").join(name)
    }

    #[test]
    fn shifted_numbers_park_before_landing() {
        let steps = plan_batch_renames(&[(p("01.png"), p("02.png")), (p("02.png"), p("03.png"))]).unwrap().steps;
        // 01→02 lands on a member, so it parks; 02→03 is free and goes first
        // (vacating 02) before the parked file finishes.
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].0, p("01.png"));
        assert!(steps[0].1.to_string_lossy().contains(".fldr-rename-"));
        assert_eq!(steps[1], (p("02.png"), p("03.png")));
        assert_eq!(steps[2].1, p("02.png"));
    }

    #[test]
    fn temporary_names_cannot_collide_with_planned_outputs() {
        let plan = plan_batch_renames(&[
            (p("a"), p("b")),
            (p("b"), p("a")),
            (p("c"), p(".fldr-rename-0.tmp")),
        ]).unwrap();
        assert_eq!(plan.parked, 2);
        assert_eq!(plan.steps.len(), 5);
        assert_ne!(plan.steps[0].1, p(".fldr-rename-0.tmp"));
        assert_eq!(plan.steps[0].1, plan.steps[3].0);
        assert_eq!(plan.steps[1].1, plan.steps[4].0);
    }

    #[cfg(windows)]
    #[test]
    fn indexed_membership_matches_existing_windows_path_comparisons() {
        let sources = [p("Ångström.txt"), p("Example.txt")];
        let contains = super::contains_path(sources.iter());
        for candidate in [p("ÅNGSTRÖM.TXT"), p("example.txt"), p("new.txt"), PathBuf::from("dir/./Example.txt")] {
            assert_eq!(contains(&candidate), sources.iter().any(|source| super::transfer::paths_equal_ci(source, &candidate)));
        }
    }

    #[cfg(windows)]
    #[test]
    fn indexed_membership_retains_case_variants_of_each_equivalent_spelling() {
        let sources = [p("Report.txt"), PathBuf::from("dir/./Report.txt")];
        assert_eq!(sources[0], sources[1]);
        let contains = super::contains_path(sources.iter());
        assert!(contains(&p("REPORT.TXT")));
        assert!(contains(&PathBuf::from("dir/./REPORT.TXT")));
    }

    #[tokio::test]
    async fn failed_parking_never_submits_its_temporary_path_for_rename() {
        let plan = plan_batch_renames(&[
            (p("a"), p("b")), (p("b"), p("c")),
            (p("x"), p("y")), (p("y"), p("z")),
        ]).unwrap();
        let unowned = plan.steps[0].1.clone();
        let owned = plan.steps[1].1.clone();
        let mut calls = Vec::new();
        super::run_batch_steps(plan.steps, plan.parked, |step, parking| {
            let success = !parking || step.0 != p("a");
            calls.push(step);
            std::future::ready(success)
        }).await;
        assert!(!calls.iter().any(|(source, _)| source == &unowned));
        assert_eq!(calls.len(), 5);
        assert_eq!(calls.last(), Some(&(owned, p("y"))));
    }

    #[test]
    fn independent_renames_stay_direct_and_noops_vanish() {
        let steps = plan_batch_renames(&[(p("a.png"), p("b.png")), (p("c.png"), p("c.png"))]).unwrap().steps;
        assert_eq!(steps, vec![(p("a.png"), p("b.png"))]);
    }
}

impl App {
    /// Rename many files in one ordered task (see [`plan_batch_renames`]); each step
    /// reports like a normal rename so the listing refreshes as before.
    pub(crate) fn rename_batch(&mut self, pairs: Vec<(PathBuf, PathBuf)>) {
        if pairs.iter().any(|(from, to)| is_network_root(from) || is_network_root(to)) { return; }
        if !self.allow_edition_action(fldr_model::edition::Feature::BatchRename, pairs.len()) {
            return;
        }
        let BatchRenamePlan { steps, parked } = match plan_batch_renames(&pairs) {
            Ok(plan) => plan,
            Err(error) => {
                self.toast_error(error.to_string());
                return;
            }
        };
        // Only the middle run lands directly on names outside the selection.
        for (from, to) in &steps[parked..steps.len() - parked] {
            if let Some(error) = rename_target_error(from, to) {
                self.toast_error(error);
                return;
            }
        }
        let jobs: Vec<_> = steps
            .into_iter()
            .map(|(from, to)| {
                let op_id = self.state.next_op_id();
                let affected = self.affected_tabs_for_path(&from);
                (from, to, op_id, affected)
            })
            .collect();
        let tx = self.tx.clone();
        let tags = self.tag_db_tx.clone();
        #[cfg(windows)]
        let owner = self.hwnd;
        self.rt.spawn(async move {
            let tags = &tags;
            run_batch_steps(jobs, parked, move |(from, to, op_id, affected), _parking| {
                let tx = tx.clone();
                async move {
                    #[cfg(windows)]
                    let actual = crate::shell_file_operation::rename_file(
                        from.clone(), to.clone(), op_id, tx, affected, owner, _parking,
                    ).await;
                    #[cfg(not(windows))]
                    let actual = fldr_core::fs::ops::rename_file(
                        from.clone(), to.clone(), op_id, tx, affected,
                    ).await.then(|| to.clone());
                    reconcile_rename(tags, from, &to, actual, _parking)
                }
            }).await;
        });
    }

    #[cfg(windows)]
    pub(crate) fn paste_shortcuts_focused(&mut self) {
        let Some(dest) = self.tab_data_for(self.state.focused_tile).and_then(|tab| tab.location.fs_dir()).map(std::path::Path::to_path_buf) else { return; };
        use crate::dnd::windows::ole_clipboard as clip;
        let seq = clip::sequence();
        if !self.can_paste_shortcuts() { return; }
        let paths = self.local_clipboard_paths(seq).map(|paths| paths.to_vec())
            .or_else(|| clip::get_clipboard_files().map(|files| files.paths))
            .or_else(|| arboard::Clipboard::new().ok()?.get().file_list().ok());
        if let Some(paths) = paths.filter(|p| !p.is_empty() && seq == clip::sequence()
            && p.iter().all(|path| super::clipboard_file::public_path(path))) {
            self.create_shortcuts_in(paths, dest);
        } else {
            self.toast_error(rust_i18n::t!("clipboard_unavailable").into_owned());
        }
    }

    #[cfg(windows)]
    pub(crate) fn create_shortcuts_in(&mut self, paths: Vec<PathBuf>, dest: PathBuf) {
        if paths.is_empty() || paths.iter().any(|path| is_network_root(path)) { return; }
        let affected_tabs = self.affected_tabs_for_path(&dest);
        // Initialize translations once on the UI thread, outside the Shell STA.
        let suffix = rust_i18n::t!("shortcut_filename_suffix").into_owned();
        let (id, cancel) = self.state.ops.start_op_labeled(paths.len(), rust_i18n::t!("op_creating_shortcuts").to_string());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let total = paths.len() as u64;
            let mut errors = Vec::new();
            for (index, source) in paths.into_iter().enumerate() {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    errors.push(fldr_model::ops::OpError { path: source, kind: fldr_model::ops::OpErrorKind::Cancelled });
                    break;
                }
                let _ = tx.send(fldr_model::app_state::BgResult::OpProgress { id, done: index as u64,
                    total, bytes_done: 0, bytes_total: 0, current_file: source.clone() });
                let target = dest.clone();
                let error_path = source.clone();
                let suffix = suffix.clone();
                match tokio::task::spawn_blocking(move || crate::shell_file_operation::create_shortcut(source, target, suffix)).await {
                    Ok(Ok(_)) => {},
                    Ok(Err(error)) => errors.push(error),
                    Err(error) => errors.push(fldr_model::ops::OpError { path: error_path, kind: fldr_model::ops::OpErrorKind::Msg(error.to_string()) }),
                }
            }
            let _ = tx.send(fldr_model::app_state::BgResult::OpComplete { id,
                result: if errors.is_empty() { Ok(()) } else { Err(errors) }, affected_tabs });
        });
    }

    pub(crate) fn affected_tabs_for_path(&self, path: &PathBuf) -> Vec<TileId> {
        self.state
            .pane_tree
            .tiles
            .iter()
            .filter_map(|(id, tile)| {
                if let Tile::Pane(p) = tile {
                    if let Some(dir) = p.location.fs_dir() {
                        if path.starts_with(dir) || dir.starts_with(path) {
                            return Some(*id);
                        }
                    }
                }
                None
            })
            .collect()
    }

    pub(crate) fn affected_tabs_for_paths<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>)
        -> std::collections::HashSet<TileId>
    {
        use std::collections::HashSet;
        use std::path::Path;
        let paths: HashSet<&Path> = paths.into_iter().map(PathBuf::as_path).collect();
        let parents: HashSet<_> = paths.iter().filter_map(|path| path.parent()).collect();
        let ancestors: HashSet<_> = parents.into_iter().flat_map(Path::ancestors).collect();
        self.state.pane_tree.tiles.iter().filter_map(|(id, tile)| {
            let Tile::Pane(pane) = tile else { return None; };
            let dir = pane.location.fs_dir()?;
            (ancestors.contains(dir) || dir.ancestors().any(|path| paths.contains(path))).then_some(*id)
        }).collect()
    }

    fn toast(&mut self, kind: ToastKind, msg: String) {
        self.state.overlay.enqueue_toast(kind, msg);
    }

    /// Queue a dismissible error toast (capped to the 5 most recent).
    pub(crate) fn toast_error(&mut self, msg: String) {
        self.toast(ToastKind::Error, msg);
    }

    /// Queue an informational toast (non-fatal).
    pub(crate) fn toast_info(&mut self, msg: String) {
        self.toast(ToastKind::Info, msg);
    }

    // -----------------------------------------------------------------------
    // Unified transfer pipeline (paste, drag-and-drop, menu copy/move, undo)
    // -----------------------------------------------------------------------

    /// Single entry point for every copy/move. Windows delegates validation,
    /// conflicts and filesystem semantics to Shell; other platforms retain core.
    pub(crate) fn request_transfer(&mut self, req: TransferRequest) {
        if req.sources.iter().any(|path| is_network_root(path))
            || network_server_root(&req.dest).is_some()
        {
            return;
        }
        if self.state.overlay.transfer_conflict.is_some() {
            self.pending_transfers.push_back(req);
            return;
        }
        tracing::info!(origin = ?req.origin, kind = ?req.kind, source_count = req.sources.len(), "transfer requested");
        // Remote sentinel dest (`remote:<id>/…`): route to the cloud uploader
        // instead of the local pipeline. Centralized here so every entry point
        // (paste, DnD, spring-load drops) gets it for free.
        #[cfg(feature = "provider-host")]
        if self.try_remote_upload(
            &req.sources,
            &req.dest,
            matches!(req.kind, TransferKind::Move),
        ) {
            return;
        }
        // Never transfer INTO a Recycle Bin folder: `$R` dirs are real on disk,
        // so validation would happily move payloads next to the `$I` metadata.
        if fldr_core::fs::paths::is_recycle_bin_path(&req.dest) {
            self.toast_error(rust_i18n::t!("op_err_dest_recycle").into_owned());
            return;
        }
        #[cfg(windows)]
        {
            #[cfg(feature = "external-transfer-lab")]
            let allow_external = matches!(req.origin,
                TransferOrigin::Paste | TransferOrigin::PasteExternalCut |
                TransferOrigin::DndInternal | TransferOrigin::DndInternalRightButton | TransferOrigin::DndExternal)
                && matches!(req.policy, ConflictPolicy::Ask)
                && req.target_names.is_none();
            #[cfg(not(feature = "external-transfer-lab"))]
            let allow_external = false;
            match crate::shell_file_operation::plan_transfer(&req) {
                Ok(items) => self.spawn_shell_transfer(items, req.kind, req.origin, allow_external),
                Err(error) => self.toast_error(op_error_text(&error)),
            }
            return;
        }
        #[cfg(not(windows))]
        {
            let outcome = transfer::validate(&req);
            if let Some(fatal) = outcome.fatal {
                self.toast_error(
                    rust_i18n::t!(
                        "op_err_dest_gone",
                        name = fatal.file_name().unwrap_or_default().to_string_lossy()
                    )
                    .into_owned(),
                );
                return;
            }
            for err in &outcome.errors {
                if err.kind == fldr_model::ops::OpErrorKind::SelfNested {
                    continue;
                }
                self.toast_error(op_error_text(err));
            }
            if outcome.valid.is_empty() {
                return;
            }
            let target_names = req.target_names.as_ref().map(|names| {
                outcome
                    .valid
                    .iter()
                    .filter_map(|valid| {
                        req.sources
                            .iter()
                            .position(|source| source == valid)
                            .and_then(|index| names.get(index).cloned())
                    })
                    .collect::<Vec<_>>()
            });
            let (conflicts, clean) =
                transfer::detect_conflicts(&outcome.valid, target_names.as_deref(), &req.dest);
            if !conflicts.is_empty() && req.policy == ConflictPolicy::Ask {
                self.state.overlay.transfer_conflict = Some(TransferConflictState {
                    request: TransferRequest {
                        target_names,
                        sources: outcome.valid,
                        ..req
                    },
                    conflicts,
                    clean,
                    per_item: None,
                    selected_action: 0,
                });
                return;
            }
            let built = transfer::build_pairs(&clean, &conflicts, &req.policy, &req.dest);
            self.spawn_transfer(built.pairs, req.kind, req.origin);
        }
    }

    /// Apply the user's choice from the conflict dialog. `None` cancels.
    pub(crate) fn apply_transfer_resolution(&mut self, policy: Option<ConflictPolicy>) {
        let Some(state) = self.state.overlay.transfer_conflict.take() else {
            return;
        };
        if let Some(policy) = policy {
            let built = transfer::build_pairs(&state.clean, &state.conflicts, &policy, &state.request.dest);
            self.spawn_transfer(built.pairs, state.request.kind, state.request.origin);
        }
        while self.state.overlay.transfer_conflict.is_none() {
            let Some(next) = self.pending_transfers.pop_front() else { break; };
            self.request_transfer(next);
        }
    }

    /// Spawn the transfer engine over already-resolved pairs.
    pub(crate) fn spawn_transfer(
        &mut self,
        pairs: Vec<TransferPair>,
        kind: TransferKind,
        origin: TransferOrigin,
    ) {
        #[cfg(windows)]
        {
            self.spawn_shell_transfer(pairs.into_iter().map(|pair| crate::shell_file_operation::NativeTransfer {
                pair, ask: false,
            }).collect(), kind, origin, false);
        }
        #[cfg(not(windows))]
        {
            if pairs.is_empty() {
                return;
            }
            let affected: std::collections::HashSet<_> = pairs
                .iter()
                .flat_map(|p| {
                    let mut tabs = self.affected_tabs_for_path(&p.src);
                    tabs.extend(self.affected_tabs_for_path(&p.dst));
                    tabs
                })
                .collect();
            let label = match kind {
                TransferKind::Copy => rust_i18n::t!("op_copying").to_string(),
                TransferKind::Move => rust_i18n::t!("op_moving").to_string(),
            };
            let (op_id, cancel) = self
                .state
                .ops
                .start_op_labeled(pairs.len(), label.to_string());
            let tx = self.tx.clone();
            let affected: Vec<_> = affected.into_iter().collect();
            self.operation_feedback.borrow_mut().begin(op_id, pairs.iter().flat_map(|pair| [pair.src.clone(), pair.dst.clone()]));
            self.rt.spawn(async move {
                transfer::execute(pairs, kind, origin, op_id, tx, cancel, affected).await;
            });
        }
    }

    #[cfg(windows)]
    fn spawn_shell_transfer(
        &mut self, items: Vec<crate::shell_file_operation::NativeTransfer>,
        kind: TransferKind, origin: TransferOrigin, _allow_external: bool,
    ) {
        if items.is_empty() { return; }
        let affected = self.affected_tabs_for_paths(items.iter().flat_map(|item| [&item.pair.src, &item.pair.dst]));
        let label = match kind {
            TransferKind::Copy => rust_i18n::t!("op_copying").to_string(),
            TransferKind::Move => rust_i18n::t!("op_moving").to_string(),
        };
        // Shell supplies its own work estimates after Advise. No pre-scan or
        // synthetic file/byte totals compete with the native progress dialog.
        let (id, cancel) = self.state.ops.start_op_labeled(0, label);
        if let Some(op) = self.state.ops.active_ops.get_mut(&id) {
            op.auto_show_popup = false;
        }
        self.operation_feedback.borrow_mut().begin(id, items.iter()
            .flat_map(|item| [item.pair.src.clone(), item.pair.dst.clone()]));
        let clipboard_sequence = matches!(origin, TransferOrigin::Paste | TransferOrigin::PasteExternalCut)
            .then(crate::dnd::windows::ole_clipboard::sequence).filter(|sequence| *sequence != 0);
        let owner = self.hwnd;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            #[cfg(feature = "external-transfer-lab")]
            if _allow_external && items.iter().all(|item| item.ask) {
                use fldr_win_space::external_copy::{self, Dispatch};
                let sources: Vec<_> = items.iter().map(|item| item.pair.src.clone()).collect();
                if let Some(directory) = items[0].pair.dst.parent().map(PathBuf::from).filter(|dir|
                    items.iter().all(|item| item.pair.dst.parent() == Some(dir.as_path()))) {
                    let worker_sources = sources.clone();
                    let worker_cancel = cancel.clone();
                    let outcome = tokio::task::spawn_blocking(move || {
                        external_copy::dispatch(&external_copy_root(), worker_sources, directory,
                            kind == TransferKind::Move, &worker_cancel)
                    }).await;
                    let report = match outcome {
                        Ok(Dispatch::Native) => None,
                        Ok(Dispatch::External(intent, outcome)) =>
                            Some(external_copy_report(&sources, Some(&intent), outcome)),
                        Ok(Dispatch::Blocked(outcome)) => Some(external_copy_report(&sources, None, outcome)),
                        Err(error) => {
                            tracing::error!(%error, "external transfer worker ended");
                            Some(external_copy_report(&sources, None, external_copy::Outcome {
                                state: external_copy::State::Unknown, items: Vec::new(),
                                detail: "Transfer ownership could not be confirmed.".into(),
                            }))
                        }
                    };
                    if let Some(mut report) = report {
                        report.clipboard_sequence = clipboard_sequence;
                        let _ = tx.send(fldr_model::app_state::BgResult::TransferComplete {
                            id, kind, origin, report, affected_tabs: affected.into_iter().collect(),
                        });
                        return;
                    }
                }
            }
            crate::shell_file_operation::transfer_native(items, kind, origin, id, tx, cancel,
                affected.into_iter().collect(), owner, clipboard_sequence).await;
        });
    }

    #[cfg(all(windows, feature = "external-transfer-lab"))]
    pub(crate) fn restore_external_copies(&mut self) {
        use fldr_win_space::external_copy;
        let pending = match external_copy::pending(&external_copy_root()) {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "could not read external Copy recovery records");
                return;
            }
        };
        for intent in pending {
            let (kind, label) = if intent.moving {
                (TransferKind::Move, rust_i18n::t!("op_moving").to_string())
            } else {
                (TransferKind::Copy, rust_i18n::t!("op_copying").to_string())
            };
            let (id, cancel) = self.state.ops.start_op_labeled(0, label);
            if let Some(op) = self.state.ops.active_ops.get_mut(&id) {
                op.auto_show_popup = false;
            }
            let tx = self.tx.clone();
            let mut affected_tabs: std::collections::HashSet<_> = intent.sources.iter()
                .flat_map(|source| self.affected_tabs_for_path(source)).collect();
            affected_tabs.extend(self.affected_tabs_for_path(&intent.directory));
            self.rt.spawn_blocking(move || {
                let outcome = external_copy::recover(&intent, &cancel);
                let report = recovered_copy_report(&intent, outcome);
                let _ = tx.send(fldr_model::app_state::BgResult::TransferComplete {
                    id, kind, origin: TransferOrigin::Menu, report,
                    affected_tabs: affected_tabs.into_iter().collect(),
                });
            });
        }
    }

    /// Re-run exact pairs (undo/redo): no conflict dialog, rename on collision.
    fn spawn_transfer_exact(&mut self, pairs: Vec<(PathBuf, PathBuf)>, kind: TransferKind) {
        let pairs = pairs
            .into_iter()
            .map(|(src, dst)| TransferPair {
                src,
                dst,
                on_conflict: Resolution::Rename,
            })
            .collect();
        self.spawn_transfer(pairs, kind, TransferOrigin::Undo);
    }

    // -----------------------------------------------------------------------
    // Entry-point wrappers
    // -----------------------------------------------------------------------

    pub(crate) fn copy_or_cut_local(&mut self, paths: Vec<PathBuf>, cut: bool) {
        if self.state.active_tab_data().is_some_and(|tab| tab.location == fldr_model::location::Location::RecycleBin) {
            let (selected, names) = self.selected_paths_with_target_names();
            if selected == paths {
                self.set_clipboard_with_names(paths, names, cut);
                return;
            }
        }
        self.set_clipboard(paths, cut);
    }

    /// Set the file clipboard: internal state always; on Windows the system
    /// clipboard too (`CF_HDROP` + preferred effect), so other apps can paste.
    /// `remote_id`: `Some(id)` when paths are remote-relative (not local FS paths).
    pub(crate) fn set_clipboard(&mut self, paths: Vec<PathBuf>, is_cut: bool) {
        self.set_clipboard_with_remote(paths, is_cut, None);
    }

    pub(crate) fn set_clipboard_with_names(
        &mut self,
        paths: Vec<PathBuf>,
        target_names: Option<Vec<std::ffi::OsString>>,
        is_cut: bool,
    ) {
        self.set_clipboard_full(paths, target_names, is_cut, None);
    }

    pub(crate) fn set_clipboard_with_remote(
        &mut self,
        paths: Vec<PathBuf>,
        is_cut: bool,
        remote_id: Option<String>,
    ) {
        self.set_clipboard_full(paths, None, is_cut, remote_id);
    }

    /// A device copy is private to this window. Retire older FLDR selections
    /// without altering the clipboard that other Windows applications see.
    #[cfg(windows)]
    pub(crate) fn clear_other_clips_for_portable(&mut self) {
        self.net.clear_clip();
        self.state.ops.clipboard = None;
    }

    #[cfg(windows)]
    pub(crate) fn can_paste_local_to_portable(&self) -> bool {
        use crate::dnd::windows::ole_clipboard as clip;
        let sequence = clip::sequence();
        // Rendering must not request a foreign data object's contents. The
        // command checks the actual drop effect and paths before uploading.
        can_offer_device_upload(
            sequence,
            self.has_portable_clip() || self.net.has_clip_at(sequence),
            self.state.ops.clipboard.as_ref(),
        ) && clip::has_file_format()
    }

    fn set_clipboard_full(
        &mut self,
        paths: Vec<PathBuf>,
        target_names: Option<Vec<std::ffi::OsString>>,
        is_cut: bool,
        remote_id: Option<String>,
    ) {
        if remote_id.is_none() && paths.iter().any(|path| is_network_root(path)) { return; }
        #[cfg(windows)]
        let paths = if remote_id.is_none() { fldr_core::fs::paths::normalize_wsl_unc_paths(paths) } else { paths };
        let paths = std::sync::Arc::new(paths);
        #[cfg(windows)]
        let mut system_sequence = None;
        // Only put local paths on the system clipboard (CF_HDROP / text/uri-list); remote paths
        // are virtual and have no meaning outside FLDR.
        if remote_id.is_none() {
            #[cfg(windows)]
            match crate::dnd::windows::ole_clipboard::set_clipboard_files(paths.clone(), is_cut, self.tx.clone(), &self.rt) {
                Ok(sequence) => {
                    system_sequence = Some(sequence);
                    self.state.system_cut_paths.clear();
                    if is_cut {
                        self.state.system_cut_paths.extend(paths.iter().map(|path| crate::ui::drag_hover::drop_path_key(path)));
                    }
                    self.dirty_all_panes = true;
                }
                Err(e) => {
                    self.toast_error(rust_i18n::t!("err_clipboard", e = e).to_string());
                    return;
                }
            }

            #[cfg(unix)]
            {
                let uri_list = crate::dnd::format_uri_list_with_cut(&paths, is_cut).replace('\0', "");
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    let _ = cb.set_text(uri_list.clone());
                    #[cfg(target_os = "linux")]
                    {
                        use arboard::{LinuxClipboardKind, SetExtLinux};
                        let _ = cb.set().clipboard(LinuxClipboardKind::Primary).text(uri_list);
                    }
                }
            }
        }
        // A failed publication must leave the previous internal copy usable.
        #[cfg(windows)]
        self.clear_portable_clip();
        self.net.clear_clip();
        self.state.ops.clipboard = Some(fldr_model::ops::ClipboardState {
            archive_source: None,
            paths,
            target_names,
            is_cut,
            #[cfg(windows)]
            system_sequence,
            remote_id,
        });
    }

    pub(crate) fn paste_files(&mut self, dest: PathBuf) {
        #[cfg(windows)]
        if self.try_portable_paste(&dest) { return; }
        if self.defer_network_paste(&dest) {return;}
        if network_server_root(&dest).is_some() || self.is_network_server_pane(self.state.focused_tile) {
            return;
        }
        // The system clipboard is the source of truth on Windows: it sees files
        // copied in Explorer, and goes stale-aware when another app replaces it.
        #[cfg(windows)]
        let sequence = crate::dnd::windows::ole_clipboard::sequence();
        #[cfg(windows)]
        if crate::dnd::windows::ole_clipboard::virtual_files_only() {
            self.paste_virtual_files(dest, sequence);
            return;
        }
        #[cfg(windows)]
        let source = {
            use crate::dnd::windows::ole_clipboard::{files_for_paste, FilePaste};

            if let Some(clip) = self.state.ops.clipboard.as_ref().filter(|clip|
                sequence != 0 && clip.system_sequence == Some(sequence))
            {
                Some((clip.paths.as_ref().clone(), clip.target_names.clone(), clip.is_cut, TransferOrigin::Paste))
            } else { match files_for_paste() {
                Some(FilePaste::VirtualCopy) => {
                    self.paste_virtual_files(dest, sequence);
                    return;
                }
                Some(FilePaste::Paths(c)) => {
                    let origin = if c.preferred_move {
                        TransferOrigin::PasteExternalCut
                    } else {
                        TransferOrigin::Paste
                    };
                    Some((c.paths, None, c.preferred_move, origin))
                }
                None => {
                    // No files on the system clipboard (another app replaced
                    // it): our internal cut/copy is stale too.
                    self.state.ops.clipboard = None;
                    None
                }
            } }
        };
        #[cfg(not(windows))]
        let source = {
            let sys_text = arboard::Clipboard::new()
                .ok()
                .and_then(|mut cb| cb.get_text().ok());

            let mut sys_files = sys_text.as_deref().and_then(|text| {
                let (paths, ext_cut) = crate::dnd::parse_uri_list_with_cut(text);
                if paths.is_empty() {
                    None
                } else {
                    Some((paths, ext_cut))
                }
            });

            // Also check arboard file_list in case the external app only exposed atoms.URI_LIST
            if sys_files.is_none() {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    if let Ok(paths) = cb.get().file_list() {
                        if !paths.is_empty() {
                            sys_files = Some((paths, false));
                        }
                    }
                }
            }

            match sys_files {
                Some((sys_paths, ext_cut)) => {
                    if let Some(internal) = &self.state.ops.clipboard {
                        if internal.paths.as_ref() == &sys_paths {
                            Some((
                                internal.paths.as_ref().clone(),
                                internal.target_names.clone(),
                                internal.is_cut,
                                TransferOrigin::Paste,
                            ))
                        } else {
                            let origin = if ext_cut {
                                TransferOrigin::PasteExternalCut
                            } else {
                                TransferOrigin::Paste
                            };
                            Some((sys_paths, None, ext_cut, origin))
                        }
                    } else {
                        let origin = if ext_cut {
                            TransferOrigin::PasteExternalCut
                        } else {
                            TransferOrigin::Paste
                        };
                        Some((sys_paths, None, ext_cut, origin))
                    }
                }
                None => {
                    let is_remote = self
                        .state
                        .ops
                        .clipboard
                        .as_ref()
                        .and_then(|c| c.remote_id.as_ref())
                        .is_some();
                    if let Some(text) = &sys_text {
                        if !text.trim().is_empty() && !is_remote {
                            self.state.ops.clipboard = None;
                        }
                    }
                    self.state.ops.clipboard.as_ref().map(|c| {
                        (
                            c.paths.as_ref().clone(),
                            c.target_names.clone(),
                            c.is_cut,
                            TransferOrigin::Paste,
                        )
                    })
                }
            }
        };

        let Some((paths, target_names, is_cut, origin)) = source else {
            #[cfg(windows)]
            self.paste_content(dest, sequence);
            return;
        };
        #[cfg(windows)]
        if sequence != crate::dnd::windows::ole_clipboard::sequence() {
            self.toast_error(rust_i18n::t!("clipboard_unavailable").into_owned());
            return;
        }
        #[cfg(feature = "provider-host")]
        if self.try_remote_upload(&paths, &dest, is_cut) {
            return;
        }
        self.request_transfer(TransferRequest {
            sources: paths,
            target_names,
            dest,
            kind: if is_cut {
                TransferKind::Move
            } else {
                TransferKind::Copy
            },
            policy: ConflictPolicy::Ask,
            origin,
        });
    }

    pub(crate) fn copy_files(
        &mut self,
        paths: Vec<PathBuf>,
        dest: PathBuf,
        origin: TransferOrigin,
    ) {
        #[cfg(feature = "provider-host")]
        if !paths.iter().any(|path| is_network_root(path))
            && self.try_remote_upload(&paths, &dest, false)
        {
            return;
        }
        self.request_transfer(TransferRequest {
            sources: paths,
            target_names: None,
            dest,
            kind: TransferKind::Copy,
            policy: ConflictPolicy::Ask,
            origin,
        });
    }

    pub(crate) fn move_files(
        &mut self,
        paths: Vec<PathBuf>,
        dest: PathBuf,
        origin: TransferOrigin,
    ) {
        #[cfg(feature = "provider-host")]
        if !paths.iter().any(|path| is_network_root(path))
            && self.try_remote_upload(&paths, &dest, true)
        {
            return;
        }
        self.request_transfer(TransferRequest {
            sources: paths,
            target_names: None,
            dest,
            kind: TransferKind::Move,
            policy: ConflictPolicy::Ask,
            origin,
        });
    }

    // -----------------------------------------------------------------------
    // Delete / rename / create
    // -----------------------------------------------------------------------

    pub(crate) fn delete_files(&mut self, paths: Vec<PathBuf>, to_trash: bool) {
        self.delete_files_opts(paths, to_trash, to_trash);
    }

    pub(crate) fn delete_files_opts(
        &mut self,
        paths: Vec<PathBuf>,
        to_trash: bool,
        record_undo: bool,
    ) {
        self.dispatch_delete(paths, to_trash, record_undo, false, false);
    }

    pub(crate) fn delete_selected_files(&mut self, paths: Vec<PathBuf>, to_trash: bool) {
        if to_trash {
            self.dispatch_delete(paths, true, true, false, false);
        } else if !paths.iter().any(|path| is_network_root(path)) {
            crate::ui::overlays::PermanentDelete::request(&mut self.permanent_delete, paths);
        }
    }

    pub(crate) fn resolve_permanent_delete(&mut self, yes: bool) {
        // Never re-read the selection here. The user approved the items in the dialog.
        if let Some(paths) = crate::ui::overlays::PermanentDelete::resolve(&mut self.permanent_delete, yes) {
            self.dispatch_delete(paths, false, false, true, false);
        }
    }

    pub(crate) fn delete_consumed_cut(&mut self, paths: Vec<PathBuf>) {
        self.dispatch_delete(paths, false, false, false, true);
    }

    fn dispatch_delete(&mut self, paths: Vec<PathBuf>, to_trash: bool, record_undo: bool, confirmed_permanent: bool, already_moved: bool) {
        #[cfg(windows)]
        let diagnostic_start = crate::delete_diagnostics::dispatch_start();
        if paths.iter().any(|path| is_network_root(path)) { return; }
        if to_trash && paths.iter().any(|path| fldr_core::vault::live::is_private(path)) {
            self.toast_error(rust_i18n::t!("op_err_trash_unsupported").into_owned());
            return;
        }
        let mut affected = self.affected_tabs_for_paths(paths.iter()).into_iter().collect::<Vec<_>>();
        if to_trash {
            affected.extend(self.recycle_bin_tabs());
        }
        let (op_id, cancel) = self
            .state
            .ops
            .start_op_labeled(paths.len(), rust_i18n::t!("op_deleting").to_string());
        if let Some(op) = self.state.ops.active_ops.get_mut(&op_id) {
            op.auto_show_popup = false;
        }
        #[cfg(not(windows))]
        {
            let progress_tx = self.tx.clone();
            self.rt.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let _ = progress_tx.send(fldr_model::app_state::BgResult::ShowDeleteProgress(op_id));
            });
        }
        #[cfg(windows)]
        crate::delete_diagnostics::begin(op_id, diagnostic_start, &paths, confirmed_permanent && !to_trash);
        let tx = self.tx.clone();
        #[cfg(windows)]
        let owner = self.hwnd;
        self.rt.spawn(async move {
            let paths = if already_moved {
                tokio::task::spawn_blocking(move || paths.into_iter().filter(|path|
                    !path.symlink_metadata().is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                ).collect()).await.unwrap_or_default()
            } else { paths };
            #[cfg(windows)]
            crate::shell_file_operation::delete_files(paths, to_trash, record_undo, confirmed_permanent, op_id, tx, cancel, affected, owner).await;
            #[cfg(not(windows))]
            { let _ = (confirmed_permanent, record_undo); fldr_core::fs::ops::delete_files(paths, to_trash, op_id, tx, cancel, affected).await; }
        });
    }

    /// Compress `paths` into a new zip in their parent directory, named after
    /// the first item ("photos.zip", uniqued to "photos (1).zip" on collision).
    pub(crate) fn compress_to_zip(&mut self, paths: Vec<PathBuf>) {
        if paths.iter().any(|path| is_network_root(path)) { return; }
        let Some(first) = paths.first() else {
            return;
        };
        let Some(parent) = first.parent().map(std::path::Path::to_path_buf) else {
            return;
        };
        let stem = first.file_stem().map_or_else(
            || "archive".to_string(),
            |s| s.to_string_lossy().into_owned(),
        );
        let dest = transfer::unique_target(&parent, std::ffi::OsStr::new(&format!("{stem}.zip")));
        let affected = self.affected_tabs_for_path(&dest);
        let (op_id, cancel) = self
            .state
            .ops
            .start_op_labeled(paths.len(), rust_i18n::t!("op_compressing").to_string());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            fldr_core::fs::compress::compress_to_zip(paths, dest, op_id, tx, cancel, affected)
                .await;
        });
    }

    // -----------------------------------------------------------------------
    // Recycle Bin operations
    // -----------------------------------------------------------------------

    /// Panes currently showing the recycle bin (refreshed after every bin op).
    fn recycle_bin_tabs(&self) -> Vec<TileId> {
        self.state
            .pane_tree
            .tiles
            .iter()
            .filter_map(|(id, tile)| match tile {
                Tile::Pane(p) if p.location == fldr_model::location::Location::RecycleBin => {
                    Some(*id)
                }
                _ => None,
            })
            .collect()
    }

    /// `(recycled $R, $I metadata, original path)` for each selected entry of the
    /// focused pane. Empty when the focused pane is not a recycle-bin listing.
    fn selected_recycle_items(&self) -> Vec<(PathBuf, PathBuf, PathBuf)> {
        let tile = self.state.focused_tile;
        let Some(ts) = self.state.tab_states.get(&tile) else {
            return Vec::new();
        };
        ts.selection
            .selected
            .iter()
            .filter_map(|&i| ts.entries.get(i))
            .filter_map(|e| {
                e.recycle_info().as_ref().map(|info| {
                    (
                        e.path(),
                        info.i_file.clone(),
                        info.original_path.clone(),
                    )
                })
            })
            .collect()
    }

    pub(crate) fn restore_selected_from_recycle_bin(&mut self) {
        let items = self.selected_recycle_items();
        if items.is_empty() {
            return;
        }
        let mut affected: Vec<TileId> = self.recycle_bin_tabs();
        for (_, _, original) in &items {
            affected.extend(self.affected_tabs_for_path(original));
        }
        let (op_id, _cancel) = self
            .state
            .ops
            .start_op_labeled(items.len(), rust_i18n::t!("op_restoring").to_string());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            fldr_core::fs::recycle_bin::restore_items(items, op_id, tx, affected).await;
        });
    }

    pub(crate) fn purge_selected_from_recycle_bin(&mut self) {
        let items: Vec<(PathBuf, PathBuf)> = self
            .selected_recycle_items()
            .into_iter()
            .map(|(r, i, _)| (r, i))
            .collect();
        if items.is_empty() {
            return;
        }
        let affected = self.recycle_bin_tabs();
        let (op_id, _cancel) = self
            .state
            .ops
            .start_op_labeled(items.len(), rust_i18n::t!("op_deleting").to_string());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            fldr_core::fs::recycle_bin::purge_items(items, op_id, tx, affected).await;
        });
    }

    pub(crate) fn empty_recycle_bin(&mut self) {
        let affected = self.recycle_bin_tabs();
        let (op_id, _cancel) = self
            .state
            .ops
            .start_op_labeled(1, rust_i18n::t!("op_emptying_bin").to_string());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            fldr_core::fs::recycle_bin::empty_bins(op_id, tx, affected).await;
        });
    }

    pub(crate) fn rename_file(&mut self, from: PathBuf, to: PathBuf) {
        if is_network_root(&from) || is_network_root(&to) { return; }
        // Renaming onto an existing entry would fail (or worse); only the
        // case-change of the same file is allowed.
        if let Some(error) = rename_target_error(&from, &to) {
            self.toast_error(error);
            return;
        }
        let tags = self.tag_db_tx.clone();
        let op_id = self.state.next_op_id();
        let affected = self.affected_tabs_for_path(&from);
        let tx = self.tx.clone();
        #[cfg(windows)]
        let owner = self.hwnd;
        self.rt.spawn(async move {
            #[cfg(windows)]
            let actual = crate::shell_file_operation::rename_file(
                from.clone(), to.clone(), op_id, tx, affected, owner, false,
            ).await;
            #[cfg(not(windows))]
            let actual = fldr_core::fs::ops::rename_file(
                from.clone(), to.clone(), op_id, tx, affected,
            ).await.then(|| to.clone());
            reconcile_rename(&tags, from, &to, actual, false);
        });
    }

    pub(crate) fn create_dir(&mut self, path: PathBuf) {
        if is_network_root(&path) { return; }
        if let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) {
            if let Err(e) = transfer::validate_filename(&name) {
                self.toast_error(filename_error_text(&e));
                return;
            }
        }
        if path.exists() {
            self.toast_error(
                rust_i18n::t!(
                    "err_collision",
                    name = path.file_name().unwrap_or_default().to_string_lossy()
                )
                .to_string(),
            );
            return;
        }
        let op_id = self.state.next_op_id();
        let affected = self.affected_tabs_for_path(&path);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            fldr_core::fs::ops::create_dir(path, op_id, tx, affected).await;
        });
    }

    pub(crate) fn create_file(&mut self, path: PathBuf) {
        if is_network_root(&path) { return; }
        if let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) {
            if let Err(e) = transfer::validate_filename(&name) {
                self.toast_error(filename_error_text(&e));
                return;
            }
        }
        if path.exists() {
            self.toast_error(
                rust_i18n::t!(
                    "err_collision",
                    name = path.file_name().unwrap_or_default().to_string_lossy()
                )
                .to_string(),
            );
            return;
        }
        let op_id = self.state.next_op_id();
        let affected = self.affected_tabs_for_path(&path);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            fldr_core::fs::ops::create_file(path, op_id, tx, affected).await;
        });
    }

    // -----------------------------------------------------------------------
    // Undo / redo
    // -----------------------------------------------------------------------

    pub(crate) fn undo(&mut self) {
        let Some(entry)=self.state.ops.undo_stack.undo.pop_back() else {return;};
        #[cfg(windows)]
        let entry = match entry {
            UndoEntry::Recycled(items) => {
                let mut affected = self.affected_tabs_for_paths(items.iter().map(|item| &item.original));
                affected.extend(self.recycle_bin_tabs());
                let (id, cancel) = self.state.ops.start_op_labeled(items.len(), rust_i18n::t!("op_restoring").into_owned());
                let tx = self.tx.clone();
                self.rt.spawn(crate::shell_file_operation::undo_recycle(items, id, tx, cancel, affected.into_iter().collect()));
                return;
            }
            entry => entry,
        };
        let UndoEntry::VerifiedTransfer {kind,items}=entry else {
            self.toast_error("Undo rejected: operation has no reliable ownership manifest".into());return;
        };
        let affected:Vec<_>=items.iter().flat_map(|item| {
            let mut tabs=self.affected_tabs_for_path(&item.source);tabs.extend(self.affected_tabs_for_path(&item.destination));tabs
        }).collect();
        let (id,_cancel)=self.state.ops.start_op_labeled(items.len(),"Undo".into());
        let tx=self.tx.clone();
        self.rt.spawn(async move {
            let result=tokio::task::spawn_blocking(move || {
                let mut errors=Vec::new();let mut removed=Vec::new();
                for item in items {
                    match fldr_core::fs::transfer_safety::undo(&item,kind) {
                        Ok(())=>removed.push(item.destination),
                        Err(_)=>errors.push(fldr_model::ops::OpError{path:item.destination,kind:fldr_model::ops::OpErrorKind::OwnershipUnknown}),
                    }
                }
                (errors,removed)
            }).await;
            let result=match result {
                Ok((errors,removed))=>{
                    if kind==TransferKind::Copy && !removed.is_empty() {let _=tx.send(fldr_model::app_state::BgResult::PathsDeleted(removed));}
                    if errors.is_empty() {Ok(())}else{Err(errors)}
                }
                Err(error)=>Err(vec![fldr_model::ops::OpError{path:PathBuf::new(),kind:fldr_model::ops::OpErrorKind::Msg(error.to_string())}]),
            };
            let _=tx.send(fldr_model::app_state::BgResult::OpComplete{id,result,affected_tabs:affected});
        });
        // Redo requires newly issued proofs after the inverse. Do not replay stale ones.
    }

    pub(crate) fn redo(&mut self) {
        if self.state.ops.undo_stack.redo.pop_back().is_some() {
            self.toast_error("Redo rejected: a fresh ownership manifest is required".into());
        }
    }
}

#[cfg(windows)]
fn can_offer_device_upload(
    sequence: u32,
    provider_owns_clip: bool,
    local: Option<&fldr_model::ops::ClipboardState>,
) -> bool {
    if sequence == 0 || provider_owns_clip { return false; }
    let Some(clip) = local else { return true; };
    if clip.remote_id.is_some() { return false; }
    // A new Windows copy may precede its clipboard-change notification.
    if clip.system_sequence != Some(sequence) { return true; }
    !clip.is_cut && clip.archive_source.is_none() && clip.target_names.is_none() && !clip.paths.is_empty()
}

#[cfg(windows)]
#[test]
fn portable_upload_uses_only_the_current_local_copy() {
    use fldr_model::ops::ClipboardState;
    let mut clip = ClipboardState {
        archive_source: None,
        paths: std::sync::Arc::new(vec![PathBuf::from(r"C:\photo.jpg")]),
        target_names: None,
        is_cut: false,
        system_sequence: Some(7),
        remote_id: None,
    };
    assert!(can_offer_device_upload(7, false, Some(&clip)));
    assert!(can_offer_device_upload(7, false, None));
    assert!(!can_offer_device_upload(0, false, None));
    assert!(!can_offer_device_upload(7, true, None));
    assert!(!can_offer_device_upload(7, true, Some(&clip)));
    clip.is_cut = true;
    assert!(!can_offer_device_upload(7, false, Some(&clip)));
    clip.is_cut = false;
    clip.target_names = Some(vec!["restored.jpg".into()]);
    assert!(!can_offer_device_upload(7, false, Some(&clip)));
    clip.target_names = None;
    clip.archive_source = Some(PathBuf::from(r"C:\photos.zip"));
    assert!(!can_offer_device_upload(7, false, Some(&clip)));
    assert!(can_offer_device_upload(8, false, Some(&clip)));
    clip.archive_source = None;
    clip.remote_id = Some("remote".into());
    clip.system_sequence = None;
    assert!(!can_offer_device_upload(8, false, Some(&clip)));
}

#[cfg(all(windows, feature = "external-transfer-lab"))]
fn external_copy_root() -> PathBuf {
    fldr_core::util::config::config_dir().join("external-transfer-v2")
}

#[cfg(all(windows, feature = "external-transfer-lab"))]
fn recovered_copy_report(
    intent: &fldr_win_space::external_copy::Intent,
    outcome: fldr_win_space::external_copy::Outcome,
) -> fldr_model::ops::TransferReport {
    use fldr_win_space::external_copy::{ItemState, State};
    if outcome.state == State::Unknown && outcome.items.iter().all(|item|
        item.actual.is_none() && matches!(item.state, ItemState::NotProcessed | ItemState::Skipped | ItemState::Failed)) {
        return fldr_model::ops::TransferReport {
            recovery_notice: Some(format!("{} — {} — {}", intent.sources.first().map_or_else(
                String::new, |p| p.display().to_string()), intent.id, outcome.detail)),
            ..Default::default()
        };
    }
    external_copy_report(&intent.sources, Some(intent), outcome)
}

#[cfg(all(windows, feature = "external-transfer-lab"))]
fn external_copy_report(
    sources: &[PathBuf], intent: Option<&fldr_win_space::external_copy::Intent>,
    outcome: fldr_win_space::external_copy::Outcome,
) -> fldr_model::ops::TransferReport {
    use fldr_model::ops::{OpError, OpErrorKind, TransferReport};
    use fldr_win_space::external_copy::{ItemState, State};
    let mut report = TransferReport::default();
    if !matches!(outcome.state, State::Unknown | State::Accepted | State::Running) {
        report.external_copy_receipt = intent.map(|job| job.file(&external_copy_root()));
    }
    report.cancelled = outcome.state == State::Cancelled;
    for (source, item) in sources.iter().zip(outcome.items) {
        match (item.state, item.actual) {
            (ItemState::Copied | ItemState::Moved, Some(actual)) => {
                report.completed.push((source.clone(), actual));
            }
            (ItemState::Skipped, _) => report.skipped.push(source.clone()),
            (ItemState::Partial, _) => report.errors.push(OpError {
                path: source.clone(),
                kind: OpErrorKind::Msg("This item was only partially transferred.".into()),
            }),
            (ItemState::Failed | ItemState::NotProcessed, _) if !report.cancelled => {
                report.errors.push(OpError {
                    path: source.clone(),
                    kind: OpErrorKind::Msg("This item did not complete.".into()),
                });
            }
            _ => {}
        }
    }
    if !matches!(outcome.state, State::Complete | State::Cancelled | State::Skipped)
        && (!outcome.detail.is_empty() || report.errors.is_empty()) {
        let detail = if outcome.detail.is_empty() {
            match outcome.state {
                State::Declined => "The pending transfer was declined before execution.",
                State::Overlap => "An overlapping transfer is active.",
                State::Partial => "The transfer completed with partial results.",
                State::Failed => "The external transfer failed.",
                _ => "The external transfer outcome is unresolved.",
            }.to_owned()
        } else { outcome.detail };
        report.errors.push(OpError {
            path: sources.first().cloned().unwrap_or_default(), kind: OpErrorKind::Msg(detail),
        });
    }
    report
}

#[cfg(all(test, windows, feature = "external-transfer-lab"))]
#[test]
fn recovered_copy_preserves_unknown_and_delivers_mutations() {
    use fldr_win_space::external_copy::{Intent, ItemResult, ItemState, Outcome, State};
    let src = PathBuf::from(r"C:\source");
    let intent = Intent::new(vec![src.clone()], PathBuf::from(r"C:\out"), false).unwrap();
    let report = recovered_copy_report(&intent, Outcome { state: State::Unknown, items: vec![],
        detail: "publication failed".into() });
    assert!(report.recovery_notice.unwrap().contains("publication failed"));
    assert!(report.errors.is_empty() && report.external_copy_receipt.is_none());
    let report = recovered_copy_report(&intent, Outcome { state: State::Complete, detail: String::new(),
        items: vec![ItemResult { source: src, actual: Some(intent.directory.join("source")), state: ItemState::Copied }] });
    assert!(report.recovery_notice.is_none());
    assert_eq!(report.completed.len(), 1);
}
