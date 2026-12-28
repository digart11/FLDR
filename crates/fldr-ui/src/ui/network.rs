//! Native network panes keep server names and metadata out of filesystem rows.
use crate::app::{nav::NavKind, App};
use fldr_core::{
    network::{
        self as wire, Access, Conflict, Event, Failure, Operation, Progress, TransferControl,
    },
    util::display::{format_date, format_size},
};
use fldr_model::{
    file_entry::FileKind,
    location::Location,
    network::{ConnectionId, Entry, Profile, RemotePath},
    pane::TabId,
    places::SidebarFeature,
    settings::ViewMode,
};
use gpui::{
    div, prelude::*, px, AnyElement, Context, Entity, Focusable, KeyDownEvent, MouseButton, Window,
};
use gpui_component::{
    h_flex,
    input::InputState,
    menu::{ContextMenuExt, PopupMenuItem},
    v_flex, ActiveTheme,
};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

#[derive(Default)]
pub(crate) struct State {
    sessions: HashMap<ConnectionId, (u64, Access)>,
    pub(crate) credential_updates: HashMap<ConnectionId, tokio::sync::watch::Receiver<bool>>,
    tabs: HashMap<TabId, Listing>,
    jobs: Vec<Job>,
    pub(crate) show: bool,
    clip: Option<Clip>,
    deferred: Option<(Clip, PathBuf)>,
    pub(crate) right_press: Option<(TabId, u64, gpui::Point<gpui::Pixels>)>,
    pub(crate) pending_copy: Option<(ConnectionId, Operation)>,
    pub(crate) pending_delete: Option<(ConnectionId, u64, Operation, String, String)>,
}
#[derive(Clone)]
struct Clip {
    id: ConnectionId,
    epoch: u64,
    entries: Vec<Entry>,
    cut: bool,
    sequence: u32,
}
struct Listing {
    original: Arc<Vec<Entry>>,
    summary: Option<fldr_model::tab::FolderSummary>,
    op: u64,
    epoch: u64,
    rows: Arc<Vec<Entry>>,
    folders: usize,
    layout: rows::Layout,
    selected: BTreeSet<usize>,
    anchor: usize,
    task: Option<tokio::task::AbortHandle>,
    ready: bool,
    error: Option<Failure>,
    prompt: Option<Prompt>,
    sort: (u8, bool),
}
enum Prompt {
    Name(Option<RemotePath>, Entity<InputState>),
}
impl Drop for Listing {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}
struct Job {
    id: u64,
    server: ConnectionId,
    label: String,
    resume: bool,
    progress: Progress,
    stop: TransferControl,
    result: Option<String>,
    conflict: Option<(String, bool, tokio::sync::oneshot::Sender<Conflict>)>,
}
impl Drop for Job {
    fn drop(&mut self) {
        if self.result.is_none() {
            self.stop.cancel();
        }
    }
}
impl State {
    pub(crate) fn selection_total(
        &self,
        t: TabId,
    ) -> fldr_model::folder_selection::SelectionTotal {
        let mut total = fldr_model::folder_selection::SelectionTotal {
            bytes: 0,
            complete: true,
            cached: false,
        };

        if let Some(listing) = self.tabs.get(&t) {
            for index in &listing.selected {
                match listing.rows.get(*index) {
                    Some(entry) if !entry.directory && !entry.link => {
                        if let Some(bytes) = entry.bytes {
                            total.bytes = total.bytes.saturating_add(bytes);
                        } else {
                            total.complete = false;
                        }
                    }
                    _ => total.complete = false,
                }
            }
        }

        total
    }

    pub(crate) fn selection_count(&self, t: TabId) -> usize {
        self.tabs.get(&t).map_or(0, |l| l.selected.len())
    }
    pub(crate) fn clear_tab(&mut self, t: TabId) {
        self.tabs.remove(&t);
    }
    pub(crate) fn clear_clip(&mut self) {
        self.clip = None;
    }
    #[cfg(windows)]
    pub(crate) fn has_clip_at(&self, sequence: u32) -> bool {
        self.clip.as_ref().is_some_and(|clip| clip.sequence == sequence)
    }
    pub(crate) fn connected(&self, id: &ConnectionId) -> bool {
        self.sessions.contains_key(id)
    }
    pub(crate) fn visible_counts(&self, t: TabId) -> fldr_model::tab::VisibleCounts {
        let Some(l) = self.tabs.get(&t) else {
            return Default::default();
        };

        let mut counts = fldr_model::tab::VisibleCounts::default();
        counts.folders_total = l.folders;
        counts.files_total = l.rows.len() - l.folders;
        counts.folders_shown = l.folders;
        counts.files_shown = counts.files_total;
        counts
    }

    fn selected(&self, t: TabId) -> Vec<Entry> {
        let Some(l) = self.tabs.get(&t) else {
            return vec![];
        };
        l.selected
            .iter()
            .filter_map(|i| l.rows.get(*i).cloned())
            .collect()
    }
}
#[derive(Clone, Copy)]
pub(crate) enum Target {
    Here,
    Tab,
    Other,
}
pub(crate) fn button(
    label: impl Into<String>,
    cx: &mut Context<App>,
    action: impl Fn(&mut App, &mut Window, &mut Context<App>) + 'static,
) -> AnyElement {
    let label = label.into();
    let hover = cx.theme().border;
    div()
        .id(gpui::SharedString::from(label.clone()))
        .text_xs()
        .px_2()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .hover(move |h| h.bg(hover))
        .child(label)
        .on_click(cx.listener(move |a, _, w, c| action(a, w, c)))
        .into_any_element()
}
impl App {
    pub(crate) fn network_profiles(&self) -> Vec<Profile> {
        self.state
            .profiles
            .active()
            .scoped::<SidebarFeature>()
            .connections
    }
    fn network_profile(&self, id: &ConnectionId) -> Option<Profile> {
        self.network_profiles().into_iter().find(|p| &p.id == id)
    }
    pub(crate) fn network_label(&self, id: &ConnectionId, path: &RemotePath) -> String {
        if path.name().is_empty() {
            self.network_profile(id)
                .map_or_else(|| "Disconnected".into(), |p| p.name)
        } else {
            path.name().into()
        }
    }
    pub(crate) fn network_crumbs(
        &self,
        t: TabId,
        id: &ConnectionId,
        path: &RemotePath,
        view: &Entity<App>,
    ) -> AnyElement {
        let mut bar = h_flex().overflow_hidden().min_w_0().text_sm();
        let mut parts = vec![path.clone()];
        while let Some(p) = parts.last().and_then(RemotePath::parent) {
            parts.push(p);
        }
        for (n, p) in parts.into_iter().rev().enumerate() {
            let loc = Location::Network(id.clone(), p.clone());
            let app = view.clone();
            bar = bar
                .child(
                    div()
                        .id(("net-crumb", n))
                        .cursor_pointer()
                        .px_1()
                        .hover(|s| s.underline())
                        .child(self.network_label(id, &p))
                        .on_click(move |_, _, cx| {
                            app.update(cx, |a, cx| {
                                a.navigate_to(t, loc.clone(), NavKind::Push);
                                cx.notify();
                            })
                        }),
                )
                .child(" / ");
        }
        bar.into_any_element()
    }
    pub(crate) fn disconnect_network(&mut self, id: &ConnectionId, cx: &mut Context<Self>) {
        self.net.sessions.remove(id);
        for job in &self.net.jobs {
            if job.server == *id && job.result.is_none() {
                job.stop.cancel();
            }
        }
        if self.net.clip.as_ref().is_some_and(|c| c.id == *id) {
            self.net.clip = None;
        }
        for t in self.state.all_pane_tile_ids() {
            if matches!(self.tab_data_for(t).map(|d|&d.location),Some(Location::Network(i,_)) if i==id)
            {
                if self
                    .rubber
                    .as_ref()
                    .is_some_and(|r| r.target == crate::app::RubberTarget::Pane(t))
                {
                    self.rubber = None;
                }
                self.net.clear_tab(t);
                self.notify_pane(t, cx);
            }
        }
        cx.notify();
    }
    pub(crate) fn open_network(
        &mut self,
        p: Profile,
        path: RemotePath,
        target: Target,
        secret: Option<wire::Secret>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.net.connected(&p.id) {
            if secret.is_none() && !p.remember {
                self.edit_native(p, target, Some(path), w, cx);
                return;
            }
            let epoch = self.state.next_op_id();
            self.net.sessions.insert(
                p.id.clone(),
                (
                    epoch,
                    Access {
                        profile: p.clone(),
                        secret,
                    },
                ),
            );
            let id = p.id.clone();
            let check = self.rt.spawn(wire::pending(id.clone()));
            cx.spawn(async move|weak,c|{
                if matches!(check.await,Ok(true)){let _=weak.update(c,|a,c|{
                    if a.net.sessions.get(&id).is_some_and(|s|s.0==epoch){
                        a.toast_error("Unfinished network transfer. Inspect both endpoints, then repeat the same copy to check for a resumable partial.".into());c.notify();
                    }
                });}
            }).detach();
        }
        let loc = Location::Network(p.id, path);
        let mut t = self.state.focused_tile;
        let other = self
            .state
            .pane_tree
            .visible_panes()
            .into_iter()
            .find(|i| *i != t);
        match target {
            Target::Here => {}
            Target::Other if other.is_some() => t = other.unwrap(),
            _ => {
                let mut data = fldr_model::pane::TabData::with_view(
                    PathBuf::new(),
                    ViewMode::Details,
                    96.,
                    false,
                );
                data.location = loc.clone();
                let Some(new) = self.insert_tab(t, data) else {
                    return;
                };
                t = new;
                if matches!(target, Target::Other) {
                    self.split_tab_at_root(t, false, false);
                }
            }
        }
        self.activate_tab(t);
        self.navigate_to(t, loc, NavKind::Push);
        self.notify_all_panes(cx);
        cx.notify();
    }
    pub(crate) fn reset_network_headers(&mut self) {
        for tab in self.net.tabs.keys().copied().collect::<Vec<_>>() {
            self.project_network_header(tab);
        }
    }

    pub(crate) fn project_network_header(&mut self, t: TabId) -> bool {
        let Some(l) = self.net.tabs.get_mut(&t) else { return false };
        let Some(ts) = self.state.tab_states.get(&t) else { return false };
        let enabled = self.state.settings.folder_header;
        if enabled && l.summary.is_none() {
            let mut summary = fldr_model::tab::FolderSummary::default();
            for e in l.original.iter() {
                summary.add(e.path.name(), e.directory, e.path.name().starts_with('.'));
            }
            l.summary = Some(summary);
        }
        let show = ts.hidden_override.unwrap_or(true);
        l.rows = if enabled && (ts.category.is_some() || !show) {
            Arc::new(l.original.iter().filter(|e|
                (show || !e.path.name().starts_with('.')) && ts.category.is_none_or(|id|
                    fldr_model::tab::category(e.path.name(), e.directory) == id)).cloned().collect())
        } else { l.original.clone() };
        l.folders = l.rows.iter().filter(|e| e.directory).count();
        l.selected.clear();
        l.anchor = 0;
        l.layout = Default::default();
        true
    }

    pub(crate) fn queue_network_listing(&mut self, t: TabId) {
        if self
            .rubber
            .as_ref()
            .is_some_and(|r| r.target == crate::app::RubberTarget::Pane(t))
        {
            self.rubber = None;
        }
        let op = self.state.next_op_id();
        let ts = self.state.tab_states.entry(t).or_default();
        ts.last_nav_op_id = op;
        ts.load_state = fldr_model::tab::LoadState::Loaded;
        self.dirty_panes.insert(t);
        // Retire the previous connection's rows even when the new session is offline.
        let sort = self.net.tabs.remove(&t).map_or((0, false), |l| l.sort);
        let Some(Location::Network(id, _)) = self.tab_data_for(t).map(|d| &d.location) else {
            return;
        };
        let Some((epoch, _)) = self.net.sessions.get(id) else {
            return;
        };
        self.net.tabs.insert(
            t,
            Listing {
                original: Arc::default(),
                summary: None,
                op,
                epoch: *epoch,
                rows: Arc::default(),
                folders: 0,
                layout: Default::default(),
                selected: Default::default(),
                anchor: 0,
                task: None,
                ready: false,
                error: None,
                prompt: None,
                sort,
            },
        );
    }
    fn load_network(
        &mut self,
        t: TabId,
        id: &ConnectionId,
        path: &RemotePath,
        cx: &mut Context<Self>,
    ) {
        let Some((epoch, a)) = self.net.sessions.get(id).cloned() else {
            return;
        };
        let Some(l) = self.net.tabs.get_mut(&t) else {
            return;
        };
        if l.ready || l.task.is_some() || epoch != l.epoch {
            return;
        }
        let op = l.op;
        let loc = Location::Network(id.clone(), path.clone());
        let p = path.clone();
        let sort = l.sort;
        let login = self.net.credential_updates.get(id).cloned();
        let header = self.state.settings.folder_header;
        let task = self.rt.spawn(async move {
            if a.secret.is_none() {
                if let Some(mut done) = login {
                    done.wait_for(|ready| *ready).await.map_err(|_| {
                        Failure::Message("Credential update failed. Edit the connection.")
                    })?;
                }
            }
            let mut rows = a.list(p).await?;
            sort_rows(&mut rows, sort);
            let summary = header.then(|| {
                let mut summary = fldr_model::tab::FolderSummary::default();
                for e in &rows {
                    summary.add(e.path.name(), e.directory, e.path.name().starts_with('.'));
                }
                summary
            });
            Ok::<_, Failure>((rows.iter().filter(|e| e.directory).count(), rows, summary))
        });
        l.task = Some(task.abort_handle());
        cx.spawn(async move |weak, cx| {
            let res = task
                .await
                .unwrap_or(Err(Failure::Message("Listing interrupted")));
            let _ = weak.update(cx, |a, cx| {
                if !a.tab_data_for(t).is_some_and(|d| d.location == loc)
                    || !a
                        .state
                        .tab_states
                        .get(&t)
                        .is_some_and(|s| s.last_nav_op_id == op)
                {
                    return;
                }
                let Some(l) = a.net.tabs.get_mut(&t) else {
                    return;
                };
                if !fldr_model::network::listing_current((l.op, l.epoch), (op, epoch)) {
                    return;
                }
                l.task = None;
                l.ready = true;
                match res {
                    Ok((folders, rows, summary)) => {
                        l.folders = folders;
                        l.rows = Arc::new(rows);
                        l.original = l.rows.clone();
                        l.summary = summary;
                        if a.state.settings.folder_header { a.project_network_header(t); }
                    }
                    Err(e) => l.error = Some(e),
                }
                a.notify_pane(t, cx);
                cx.notify();
            });
        })
        .detach();
    }
    fn trust_network(&mut self, t: TabId, p: Profile, fp: String, cx: &mut Context<Self>) {
        let Some(l) = self.net.tabs.get_mut(&t) else {
            return;
        };
        let op = l.op;
        l.error = None;
        l.ready = false;
        let task = self.rt.spawn(wire::trust(p, fp));
        l.task = Some(task.abort_handle());
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |a, cx| {
                let Some(l) = a.net.tabs.get_mut(&t).filter(|l| l.op == op) else {
                    return;
                };
                l.task = None;
                if !matches!(result, Ok(Ok(()))) {
                    l.ready = true;
                    l.error = Some(Failure::Message("Unable to save trusted host key"));
                }
                a.notify_pane(t, cx);
            });
        })
        .detach();
    }
}
fn sort_rows(rows: &mut [Entry], (column, desc): (u8, bool)) {
    fn extension(e: &Entry) -> &str {
        e.path.name().rsplit_once('.').filter(|(stem,_)| !stem.is_empty()).map_or("", |(_,ext)|ext)
    }
    rows.sort_by(|a, b| {
        let cmp = match column {
            1 => a.bytes.cmp(&b.bytes),
            2 => a.modified.cmp(&b.modified),
            3 => extension(a).cmp(extension(b)),
            _ => std::cmp::Ordering::Equal,
        }
        .then_with(|| a.path.name().cmp(b.path.name()));
        b.directory
            .cmp(&a.directory)
            .then(if desc { cmp.reverse() } else { cmp })
    });
}

mod rows;
pub(crate) use rows::NetworkDrag;
#[derive(Clone, Copy)]
enum Command {
    Open(Target),
    Copy(bool),
    Paste,
    New,
    Rename,
    Delete,
    SelectAll,
    Refresh,
    Disconnect,
    Transfers,
}
fn sequence() -> u32 {
    #[cfg(windows)]
    {
        crate::dnd::windows::ole_clipboard::sequence()
    }
    #[cfg(not(windows))]
    {
        0
    }
}
impl App {
    fn command_network(&mut self, t: TabId, cmd: Command, w: &mut Window, c: &mut Context<Self>) {
        let Some(Location::Network(id, path)) = self.tab_data_for(t).map(|t| t.location.clone())
        else {
            return;
        };
        self.activate_tab(t);
        let rows = self.net.selected(t);
        let Some(l) = self.net.tabs.get_mut(&t) else {
            return;
        };
        match cmd {
            Command::Open(target) => {
                if let [e] = rows.as_slice() {
                    if e.directory && !e.link {
                        if let Some(p) = self.network_profile(&id) {
                            self.open_network(p, e.path.clone(), target, None, w, c);
                        }
                    }
                }
            }
            Command::Copy(cut) if !rows.is_empty() => {
                self.net.clip = Some(Clip {
                    id,
                    epoch: l.epoch,
                    entries: rows,
                    cut,
                    sequence: sequence(),
                });
                #[cfg(windows)]
                self.clear_portable_clip();
                self.state.ops.clipboard = None;
            }
            Command::Paste => {
                if let Some(clip) = self
                    .net
                    .clip
                    .clone()
                    .filter(|clip| clip.sequence == sequence())
                {
                    if clip.id == id && clip.epoch == l.epoch && clip.cut {
                        self.net.clip = None;
                        self.launch_network(id, Operation::Move(clip.entries, path), c);
                    } else {
                        self.toast_error(
                            "Use Cut to move within one server, or copy to a local folder.".into(),
                        );
                    }
                } else if let Some(local) = self.state.ops.clipboard.as_ref().filter(|clip| {
                    clip.remote_id.is_none()
                        && clip.archive_source.is_none()
                        && !clip.is_cut
                        && clip.target_names.is_none()
                }) {
                    #[cfg(windows)]
                    if local.system_sequence.is_some_and(|s| s != sequence()) {
                        self.toast_error("Copy local files in FLDR first".into());
                        return;
                    }
                    self.launch_network(
                        id,
                        Operation::Upload(local.paths.as_ref().clone(), path),
                        c,
                    );
                } else {
                    self.toast_error(
                        "Copy local files in FLDR first. Cross-server moves are unavailable."
                            .into(),
                    );
                }
            }
            Command::New | Command::Rename => {
                let old = if matches!(cmd, Command::Rename) {
                    if rows.len() != 1 {
                        return;
                    }
                    Some(rows[0].path.clone())
                } else {
                    None
                };
                let input = super::text_input::single_line(
                    w,
                    c,
                    "Name",
                    old.as_ref().map_or("", RemotePath::name),
                );
                w.focus(&input.read(c).focus_handle(c), c);
                l.prompt = Some(Prompt::Name(old, input));
            }
            Command::Delete if !rows.is_empty() => {
                let recursive = rows.iter().any(|e| e.directory);
                let title = if rows.len() == 1 {
                    format!("Permanently delete “{}”?", rows[0].path.name())
                } else {
                    format!("Permanently delete {} items?", rows.len())
                };
                let detail = if recursive {
                    "All files and subfolders inside the selected folders will also be deleted. This bypasses the Recycle Bin and cannot be undone."
                } else {
                    "This bypasses the Recycle Bin and cannot be undone."
                };
                if let Some((epoch, _)) = self.net.sessions.get(&id) {
                    self.net.pending_delete = Some((
                        id,
                        *epoch,
                        Operation::Delete(rows, recursive),
                        title,
                        detail.to_string(),
                    ));
                }
            }
            Command::SelectAll => l.selected = (0..l.rows.len()).collect(),
            Command::Disconnect => self.disconnect_network(&id, c),
            Command::Refresh => self.queue_network_listing(t),
            Command::Transfers => self.net.show = true,
            _ => {}
        }
        self.notify_pane(t, c);
        c.notify();
    }
    fn submit_prompt(&mut self, t: TabId, c: &mut Context<Self>) {
        let Some(Location::Network(id, path)) = self.tab_data_for(t).map(|t| t.location.clone())
        else {
            return;
        };
        let Some(prompt) = self.net.tabs.get_mut(&t).and_then(|l| l.prompt.take()) else {
            return;
        };
        let op = match prompt {
            Prompt::Name(old, input) => {
                let Ok(dst) = path.child(&input.read(c).value()) else {
                    self.toast_error("Invalid remote filename".into());
                    self.notify_pane(t, c);
                    return;
                };
                match old {
                    Some(src) => Operation::Rename(src, dst),
                    None => Operation::Create(dst),
                }
            }
        };
        self.launch_network(id, op, c);
        self.notify_pane(t, c);
    }
    pub(crate) fn network_key(
        &mut self,
        ev: &KeyDownEvent,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> bool {
        let t = self.state.focused_tile;
        if !self.net.tabs.contains_key(&t) || self.active_claim().is_some() {
            return false;
        }
        let k = &ev.keystroke;
        if k.modifiers.alt || k.modifiers.platform {
            return false;
        }
        let cmd = match (k.modifiers.control, k.key.as_str()) {
            (true, "c") => Command::Copy(false),
            (true, "x") => Command::Copy(true),
            (true, "v") => Command::Paste,
            (true, "a") => Command::SelectAll,
            (true, "n") if k.modifiers.shift => Command::New,
            (false, "delete") => Command::Delete,
            (false, "f2") => Command::Rename,
            (false, "enter") => Command::Open(Target::Here),
            (false, "f5") => Command::Refresh,
            _ => return false,
        };
        self.command_network(t, cmd, w, c);
        true
    }
    pub(crate) fn defer_network_paste(&mut self, dest: &std::path::Path) -> bool {
        let Some(clip) = self.net.clip.as_ref() else {
            return false;
        };
        if clip.sequence != sequence() {
            self.net.clear_clip();
            return false;
        }
        if clip.cut {
            self.toast_error("Moves across providers are unavailable. Use Copy.".into());
            return true;
        }
        self.net.deferred = Some((clip.clone(), dest.to_owned()));
        true
    }
    pub(crate) fn release_remote_drag(
        &mut self,
        pos: gpui::Point<gpui::Pixels>,
        c: &mut Context<Self>,
    ) {
        let Some((src, op, origin)) = self.net.right_press.take() else {
            return;
        };
        let d = pos - origin;
        if f32::from(d.x).abs().max(f32::from(d.y).abs()) < 4.
            || !self.net.tabs.get(&src).is_some_and(|l| l.op == op)
        {
            return;
        }
        let Some(Location::Network(id, _)) = self.tab_data_for(src).map(|d| d.location.clone())
        else {
            return;
        };
        let Some(crate::ui::drag_hover::DragHoverDropCommand::TransferTo(dst)) =
            self.drag_hover_drop_command_at(f32::from(pos.x), f32::from(pos.y))
        else {
            return;
        };
        let rows = self.net.selected(src);
        if !rows.is_empty() && dst.is_absolute() {
            self.net.pending_copy = Some((id, Operation::Download(rows, dst)));
            c.notify();
        }
    }
    fn confirm_network(
        &self,
        id: ConnectionId,
        op: Operation,
        title: &str,
        detail: &str,
        w: &mut Window,
        c: &mut Context<Self>,
    ) {
        let Some((epoch, _)) = self.net.sessions.get(&id) else {
            return;
        };
        let epoch = *epoch;
        let delete = matches!(op, Operation::Delete(..));
        let choice = w.prompt(
            if delete {
                gpui::PromptLevel::Warning
            } else {
                gpui::PromptLevel::Info
            },
            title,
            Some(detail),
            &[
                "Cancel",
                if delete {
                    "Delete permanently"
                } else {
                    "Copy here"
                },
            ],
            c,
        );
        c.spawn(async move |weak, c| {
            if choice.await == Ok(1) {
                let _ = weak.update(c, |a, c| {
                    if a.net.sessions.get(&id).is_some_and(|s| s.0 == epoch) {
                        a.launch_network(id, op, c);
                    }
                });
            }
        })
        .detach();
    }
    pub(crate) fn execute_network_menu_copy(
        &mut self,
        id: ConnectionId,
        epoch: u64,
        op: Operation,
        c: &mut Context<Self>,
    ) {
        if self.net.sessions.get(&id).is_some_and(|s| s.0 == epoch) {
            self.launch_network(id, op, c);
        }
    }

    pub(crate) fn pump_network_paste(&mut self, w: &mut Window, c: &mut Context<Self>) {
        if let Some((id, op)) = self.net.pending_copy.take() {
            #[cfg(windows)]
            if let Some((epoch, _)) = self.net.sessions.get(&id) {
                self.pending_right_drop = Some(crate::ui::shell_context_menu::PendingRightDrop {
                    network: Some((id, *epoch, op)),
                    paths: Vec::new(),
                    dest: PathBuf::new(),
                    from_self: true,
                    allowed: windows::Win32::System::Ole::DROPEFFECT_COPY,
                    copy_here: true,
                    move_here: false,
                    shortcut_here: false,
                    anchor: w.mouse_position(),
                });
                self.open_pending_right_drop(w, c);
            }
            #[cfg(not(windows))]
            self.confirm_network(
                id,
                op,
                "Copy selected items here?",
                "The source files will be kept.",
                w,
                c,
            );
        }
        if let Some((clip, path)) = self.net.deferred.take() {
            if self
                .net
                .sessions
                .get(&clip.id)
                .is_some_and(|s| s.0 == clip.epoch)
            {
                self.launch_network(clip.id, Operation::Download(clip.entries, path), c);
            }
        }
    }
    pub(crate) fn launch_network(
        &mut self,
        server: ConnectionId,
        op: Operation,
        c: &mut Context<Self>,
    ) {
        let Some((epoch, access)) = self.net.sessions.get(&server).cloned() else {
            return;
        };
        if self.net.jobs.len() >= 30 {
            if let Some(i) = self.net.jobs.iter().position(|j| j.result.is_some()) {
                self.net.jobs.remove(i);
            } else {
                self.toast_error("Transfer queue full".into());
                return;
            }
        }
        let id = self.state.next_op_id();
        let stop = TransferControl::default();
        let verb = match &op {
            Operation::Upload(..) => "Upload",
            Operation::Download(..) => "Download",
            Operation::Rename(..) => "Rename",
            Operation::Move(..) => "Move",
            Operation::Create(..) => "New folder",
            Operation::Delete(..) => "Delete",
        };
        let dest = match &op {
            Operation::Download(_, p) => Some(p.clone()),
            _ => None,
        };
        self.net.jobs.push(Job {
            id,
            server: server.clone(),
            label: format!("{verb} · {}", access.profile.name),
            resume: false,
            progress: Default::default(),
            stop: stop.clone(),
            result: None,
            conflict: None,
        });
        let (tx, rx) = flume::bounded(4);
        let task = self.rt.spawn(async move { access.run(op, tx, stop).await });
        self.net.show = true;
        c.notify();
        c.spawn(async move |weak, c| {
            while let Ok(event) = rx.recv_async().await {
                if weak
                    .update(c, |a, c| {
                        let Some(j) = a.net.jobs.iter_mut().find(|j| j.id == id) else {
                            return;
                        };
                        match event {
                            Event::Progress(p) => j.progress = p,
                            Event::Resume(n, b, s) => {
                                j.resume = true;
                                j.conflict = Some((n, b, s));
                                a.net.show = true;
                            }
                            Event::Conflict(n, b, s) => {
                                j.resume = false;
                                j.conflict = Some((n, b, s));
                                a.net.show = true;
                            }
                        }
                        if a.net.show {
                            c.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = task.await.unwrap_or(Err(Failure::Unknown));
            let _ = weak.update(c, |a, c| {
                let Some(j) = a.net.jobs.iter_mut().find(|j| j.id == id) else {
                    return;
                };
                j.conflict = None;
                if result.is_err() {
                    a.net.show = true;
                }
                j.result = Some(match result {
                    Ok(p) => {
                        let text =
                            format!("Done · {} completed · {} skipped", p.finished, p.skipped);
                        j.progress = p;
                        text
                    }
                    Err(e) => format!(
                        "{} · {} completed · {} skipped",
                        e.message(),
                        j.progress.finished,
                        j.progress.skipped
                    ),
                });
                if a.net.sessions.get(&server).is_some_and(|s| s.0 == epoch) {
                    for t in a.state.pane_tree.visible_panes() {
                        if let Some(loc) = a.tab_data_for(t).map(|d| d.location.clone()) {
                            match &loc {
                                Location::Network(i, _) if i == &server && dest.is_none() => {
                                    a.queue_network_listing(t)
                                }
                                Location::Directory(p) if Some(p) == dest.as_ref() => {
                                    a.spawn_list(t, loc)
                                }
                                _ => continue,
                            }
                            a.notify_pane(t, c);
                        }
                    }
                }
                c.notify();
            });
        })
        .detach();
    }
    pub(crate) fn network_jobs(&self, c: &mut Context<Self>) -> Vec<AnyElement> {
        self.net
            .jobs
            .iter()
            .rev()
            .map(|j| {
                let id = j.id;
                let p = &j.progress;
                let mut row = v_flex()
                    .id(("native-job", id))
                    .gap_1()
                    .text_xs()
                    .child(j.label.clone());
                if let Some(result) = &j.result {
                    row = row.child(format!("{} · {result}", format_size(p.bytes)));
                } else {
                    let rate = p.rate;
                    let status = if j.stop.is_cancelled() {
                        "Cancelling"
                    } else if j.conflict.is_some() {
                        "Waiting for decision"
                    } else if p.status.is_empty() {
                        "Connecting"
                    } else {
                        p.status
                    };
                    let items = p.items.map_or_else(
                        || format!("{} completed", p.finished),
                        |total| {
                            format!(
                                "{} completed · {}{} remaining",
                                p.finished,
                                total.saturating_sub(p.finished + p.skipped),
                                if p.recursive { " known" } else { "" }
                            )
                        },
                    );
                    row = row
                        .child(div().truncate().child(format!("{status} · {}", p.filename)))
                        .child(items);
                    if let Some(total) = p.total.filter(|n| *n > 0) {
                        let fraction = (p.bytes as f64 / total as f64).clamp(0., 1.) as f32;
                        row = row.child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .h(px(4.))
                                        .rounded_full()
                                        .bg(c.theme().border)
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui::relative(fraction))
                                                .rounded_full()
                                                .bg(c.theme().accent),
                                        ),
                                )
                                .child(format!("{:.1}%", fraction * 100.)),
                        );
                    }
                    let eta = p.total.map_or_else(String::new, |n| {
                        if rate == 0 {
                            return format!(" / {}", format_size(n));
                        }
                        format!(
                            " / {} · {}s left",
                            format_size(n),
                            n.saturating_sub(p.bytes).div_ceil(rate)
                        )
                    });
                    row = row.child(
                        h_flex()
                            .justify_between()
                            .child(format!(
                                "{}{} · {}/s",
                                format_size(p.bytes),
                                eta,
                                format_size(rate)
                            ))
                            .child(button("Cancel", c, move |a, _, c| {
                                if let Some(j) = a.net.jobs.iter().find(|j| j.id == id) {
                                    j.stop.cancel();
                                    c.notify();
                                }
                            })),
                    );
                    if let Some((name, replace, _)) = &j.conflict {
                        row = row.child(if j.resume {
                            name.clone()
                        } else {
                            format!("Already exists: {name}")
                        });
                        let mut choices = h_flex();
                        let options = if j.resume {
                            vec![("Resume", Conflict::Resume), ("Restart", Conflict::Restart)]
                        } else {
                            vec![
                                ("Skip", Conflict::Skip),
                                ("Keep both", Conflict::Keep),
                                ("Replace", Conflict::Replace),
                            ]
                        };
                        for (label, choice) in options {
                            if matches!(choice, Conflict::Resume | Conflict::Replace) && !*replace {
                                continue;
                            }
                            choices = choices.child(button(label, c, move |a, _, c| {
                                if let Some((_, _, tx)) = a
                                    .net
                                    .jobs
                                    .iter_mut()
                                    .find(|j| j.id == id)
                                    .and_then(|j| j.conflict.take())
                                {
                                    let _ = tx.send(choice);
                                }
                                c.notify();
                            }));
                        }
                        row = row.child(choices);
                    }
                }
                row.into_any_element()
            })
            .collect()
    }
}

impl App {
    pub(crate) fn network_type_select(&mut self, t: TabId, seed: String, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        let previous = self.typed_selection.take().filter(|(pane, _, at)| {
            *pane == t && now.duration_since(*at) < Duration::from_millis(900)
        });
        let mut query = previous.map_or_else(String::new, |(_, q, _)| q);
        query.push_str(&seed);

        let grid = self
            .tab_data_for(t)
            .is_some_and(|d| d.view_mode == ViewMode::Grid);
        let width = self
            .state
            .tab_states
            .get(&t)
            .map_or(400., |s| s.last_pane_width);
        let columns = if grid {
            ((width / 124.) as usize).max(1)
        } else {
            1
        };

        let mut found = None;

        if let Some(l) = self.net.tabs.get_mut(&t) {
            let prefix = query.to_lowercase();

            found = l
                .rows
                .iter()
                .position(|e| e.path.name().to_lowercase().starts_with(&prefix));

            if found.is_none() && !l.rows.is_empty() {
                query = seed;
                let prefix = query.to_lowercase();
                let len = l.rows.len();

                found = (1..=len)
                    .map(|offset| (l.anchor + offset) % len)
                    .find(|&i| l.rows[i].path.name().to_lowercase().starts_with(&prefix));
            }

            if let Some(i) = found {
                l.selected = BTreeSet::from([i]);
                l.anchor = i;
            }
        }

        self.typed_selection = Some((t, query, now));

        if let Some(i) = found {
            self.scroll_handle_for(t)
                .scroll_to_item(i / columns, gpui::ScrollStrategy::Nearest);
            self.notify_pane(t, cx);
            cx.notify();
        }
    }
}

impl App {
    pub(crate) fn render_network_delete(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some((_, _, _, title, detail)) = self.net.pending_delete.as_ref() else {
            return div().into_any_element();
        };
        let title = title.clone();
        let detail = detail.clone();
        let theme = cx.theme();
        let bg = theme.popover;
        let fg = theme.popover_foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let red = gpui::rgb(0xc93636);
        let view = cx.entity();
        let focus = self.overlay_focus(cx);
        let cancel = view.clone();
        let confirm = view.clone();

        let panel = v_flex()
            .w(px(420.))
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .rounded_lg()
            .shadow_lg()
            .occlude()
            .p_4()
            .gap_3()
            .track_focus(&focus)
            .capture_key_down(cx.listener(|a, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    a.net.pending_delete = None;
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(div().text_sm().text_color(muted).child(detail))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .id("network-delete-cancel")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(|h| h.bg(border))
                            .child("Cancel")
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cancel.update(cx, |a, cx| {
                                    a.net.pending_delete = None;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        div()
                            .id("network-delete-confirm")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(red)
                            .text_color(gpui::rgb(0xffffff))
                            .cursor_pointer()
                            .child("Delete permanently")
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                confirm.update(cx, |a, cx| {
                                    if let Some((id, epoch, op, _, _)) = a.net.pending_delete.take()
                                    {
                                        if a.net.sessions.get(&id).is_some_and(|s| s.0 == epoch) {
                                            a.launch_network(id, op, cx);
                                        }
                                    }
                                    cx.notify();
                                });
                            }),
                    ),
            );

        self.overlay_scrim_custom(
            "scrim-network-delete",
            view,
            |a| a.net.pending_delete = None,
            focus,
            panel.into_any_element(),
            cx,
        )
    }
}
