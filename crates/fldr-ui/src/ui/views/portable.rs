//! Portable locations share the tab, chrome, navigation history and selection
//! model. Only WPD workers see device objects. They never become filesystem paths.
use crate::app::{nav::NavKind, App};
use crate::dnd::windows::ole_clipboard as clipboard;
use crate::input::action::Action;
use crate::ui::drag_hover::{portable_local_path, portable_upload_allowed};
use fldr_core::util::display::{format_date, format_size};
use fldr_model::{
    location::{Location, PortablePath},
    pane::TabId,
    settings::ViewMode,
    tab::SelectionState,
};
use fldr_model::{pane::FolderOrder, tab::VisibleCounts};
use fldr_win_space::portable::{self, Device, Object, Progress, Reply, Request, Session};
use gpui::{
    div, img, prelude::*, px, AnyElement, Context, Entity, KeyDownEvent, MouseButton, RenderImage,
    Window,
};
use gpui_component::ElementExt;
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::InputState,
    menu::{ContextMenuExt, PopupMenuItem},
    v_flex, ActiveTheme, Sizable,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

mod progress;
mod selection;
pub(crate) use selection::Marquee;
use selection::Press;

#[derive(Default)]
pub(crate) struct PortableState {
    devices: Vec<Device>,
    scanned: bool,
    scanning: bool,
    requested: bool,
    generation: Arc<()>,
    pending: HashSet<TabId>,
    tabs: HashMap<TabId, Browser>,
    clip: Option<(u32, Option<Payload>)>,
    upload: Option<(TabId, Arc<()>, PortablePath, Vec<PathBuf>)>,
    download: Option<(Payload, PathBuf)>,
    transfer: Option<(Arc<Operation>, String)>,
    workers: Vec<(String, std::sync::Weak<SessionSignal>)>,
}
impl PortableState {
    pub(crate) fn busy(&self, t: TabId) -> bool {
        self.tabs
            .get(&t)
            .is_some_and(|b| b.cancel.is_some() || b.edit.is_some() || self.transfer.is_some())
            || self.upload.as_ref().is_some_and(|(tab, ..)| *tab == t)
    }
    pub(crate) fn clear_clip(&mut self) {
        self.clip = None;
    }
    pub(crate) fn request_discovery(&mut self) {
        self.requested = true;
    }
    pub(crate) fn request_listing(&mut self, t: TabId) {
        self.pending.insert(t);
    }
    pub(crate) fn close(&mut self, t: TabId) {
        self.tabs.remove(&t);
        self.pending.remove(&t);
    }
}
impl Drop for PortableState {
    fn drop(&mut self) {
        if let Some((stop, _)) = &self.transfer {
            stop.cancel();
        }
    }
}

#[derive(Default, PartialEq, Eq)]
struct Filter {
    query: String,
    files: bool,
    folders: bool,
    order: FolderOrder,
}

// These synthetic keys live only in ThumbnailCache. They contain no device
// name, object ID or valid path, and never enter a filesystem request queue.
struct GridPreviews {
    generation: u64,
    budget: Arc<portable::PreviewBudget>,
    pending: Option<Arc<Operation>>,
    attempted: HashMap<usize, usize>,
}
impl Default for GridPreviews {
    fn default() -> Self {
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            budget: Default::default(),
            pending: None,
            attempted: Default::default(),
        }
    }
}
impl GridPreviews {
    fn key(&self, index: usize) -> PathBuf {
        PathBuf::from(format!("\0wpd/{}/{}", self.generation, index))
    }
    fn cancel(&mut self) {
        if let Some(op) = &self.pending {
            op.cancel();
        }
    }
    fn begin(&mut self, index: usize, pos: usize, viewport: std::ops::Range<usize>) -> bool {
        if self.pending.is_some() || !viewport.contains(&pos) {
            return false;
        }
        // Avoid a cycle of repeated downloads when a viewport is larger
        // than the configured texture budget. Retry on a later visit.
        self.attempted.retain(|_, p| viewport.contains(p));
        self.attempted.insert(index, pos).is_none()
    }
}

struct Browser {
    device: Device,
    path: PortablePath,
    jobs: Queue,
    trail: Vec<Object>,
    rows: Vec<Object>,
    visible: Vec<usize>,
    filter: Option<Filter>,
    counts: VisibleCounts,
    selection: SelectionState,
    sort: (u8, bool),
    columns: usize,
    status: String,
    edit: Option<Edit>,
    delete_errors: Vec<(Object, String)>,
    error_index: usize,
    input: Entity<InputState>,
    cancel: Option<Arc<Operation>>,
    ready: bool,
    waiting_for_copy: bool,
    thumb: Option<Arc<RenderImage>>,
    previews: GridPreviews,
    epoch: Arc<()>,
}
impl Browser {
    fn selected(&self) -> Vec<Object> {
        self.visible
            .iter()
            .filter(|i| self.selection.selected.contains(*i))
            .filter_map(|&i| self.rows.get(i).cloned())
            .collect()
    }
    fn payload(&self) -> Option<Payload> {
        if !self.idle() || self.selection.selected.is_empty() {
            return None;
        }
        let items = self.selected();
        if items.is_empty() || items.iter().any(|o| o.storage) {
            return None;
        }
        Some(Payload {
            device: self.device.clone(),
            jobs: self.jobs.clone(),
            parent: self.trail.last()?.clone(),
            items,
        })
    }
    fn idle(&self) -> bool {
        self.ready && !self.jobs.retired() && self.cancel.is_none() && self.edit.is_none()
    }
    fn stop(&mut self) {
        self.previews.cancel();
        if let Some(stop) = self.cancel.take() {
            stop.cancel();
        }
    }
    fn invalidate(&mut self) {
        self.previews.cancel();
        self.edit = None;
        self.delete_errors.clear();
        self.ready = false;
        self.waiting_for_copy = false;
        self.trail.clear();
        self.rows.clear();
        self.visible.clear();
        self.counts = VisibleCounts::default();
        self.thumb = None;
        self.selection.clear();
        self.filter = None;
        self.epoch = Arc::new(());
    }
    fn install_listing(&mut self, trail: Vec<Object>, rows: Vec<Object>) {
        self.status.clear();
        self.ready = true;
        self.trail = trail;
        self.previews = GridPreviews::default();
        self.rows = rows;
        self.visible.clear();
        self.counts = VisibleCounts::default();
        self.thumb = None;
        self.filter = None;
        self.selection.clear();
        self.epoch = Arc::new(());
    }

    fn project(&mut self, filter: Filter) {
        if !self.ready || self.filter.as_ref() == Some(&filter) {
            return;
        }
        self.visible.clear();
        let mut counts = VisibleCounts::default();
        for (i, o) in self.rows.iter().enumerate() {
            if o.folder {
                counts.folders_total += 1;
            } else {
                counts.files_total += 1;
            }
            if !(if o.folder {
                filter.folders
            } else {
                filter.files
            }) || (!filter.query.is_empty() && !o.name.to_lowercase().contains(&filter.query))
            {
                continue;
            }
            self.visible.push(i);
            if o.folder {
                counts.folders_shown += 1;
            } else {
                counts.files_shown += 1;
                counts.bytes_shown += u128::from(o.size.unwrap_or_default());
            }
        }
        self.counts = counts;
        self.filter = Some(filter);
        self.reorder();
        self.selection.retain_visible(&self.visible);
        if matches!(self.edit, Some(Edit::Delete(_))) {
            self.edit = None;
        }
        self.epoch = Arc::new(());
    }
    fn reorder(&mut self) {
        let (col, rev) = self.sort;
        let order = self.filter.as_ref().map(|f| f.order).unwrap_or_default();
        let rows = &self.rows;
        self.visible
            .sort_by_cached_key(|&i| rows[i].name.to_lowercase());
        if rev {
            self.visible.reverse();
        }
        self.visible.sort_by(|&x, &y| {
            let (a, b) = (&rows[x], &rows[y]);
            let cmp = match col {
                1 => a.size.cmp(&b.size),
                2 => a.modified.cmp(&b.modified),
                _ => std::cmp::Ordering::Equal,
            };
            let grouping = match order {
                FolderOrder::FoldersFirst => b.folder.cmp(&a.folder),
                FolderOrder::FoldersLast => a.folder.cmp(&b.folder),
                FolderOrder::Mixed => std::cmp::Ordering::Equal,
            };
            grouping.then(if rev { cmp.reverse() } else { cmp })
        });
    }
}
impl Drop for Browser {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
struct Payload {
    device: Device,
    jobs: Queue,
    parent: Object,
    items: Vec<Object>,
}
#[derive(Clone)]
pub(crate) struct PortableDrag(TabId, Arc<()>, usize, String);
impl Render for PortableDrag {
    fn render(&mut self, _: &mut Window, c: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .bg(c.theme().popover)
            .rounded_md()
            .px_2()
            .py_1()
            .child(self.3.clone())
    }
}

// A blocked COM call cannot be joined on the GPUI thread. Retiring its
// queue prevents any later use of those IDs, including from the clipboard.
#[derive(Default)]
struct SessionSignal {
    closed: AtomicBool,
    wake: tokio::sync::Notify,
}
#[derive(Clone)]
struct Queue {
    tx: flume::Sender<Job>,
    retired: Arc<SessionSignal>,
}
impl Queue {
    fn retired(&self) -> bool {
        self.retired.closed.load(Ordering::Acquire)
    }
    fn submit(&self, job: Job) -> bool {
        !self.retired() && self.tx.try_send(job).is_ok()
    }
}
struct Operation {
    stop: Arc<AtomicBool>,
    wake: tokio::sync::Notify,
    retired: Arc<SessionSignal>,
    delete: Option<Arc<portable::DeleteMonitor>>,
    totals: std::sync::OnceLock<(usize, u64)>,
}
impl Operation {
    fn new(retired: &Arc<SessionSignal>, delete: bool) -> Arc<Self> {
        Arc::new(Self {
            stop: Default::default(),
            wake: Default::default(),
            retired: retired.clone(),
            delete: delete.then(Default::default),
            totals: Default::default(),
        })
    }
    fn cancel(&self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            self.wake.notify_one();
        }
    }
    fn abandoned(&self, cancelled: bool) -> Event {
        self.retired.closed.store(true, Ordering::Release);
        self.retired.wake.notify_waiters();
        self.cancel();
        let reason = if cancelled {
            "Cancelled"
        } else {
            "Device timed out"
        };
        let error = if let Some(d) = &self.delete {
            d.interrupt();
            format!("{reason} while {}", d.stage())
        } else {
            reason.to_owned()
        };
        tracing::warn!(operation=%error,"Retiring unresponsive WPD session");
        Event::Finish(Err(error))
    }
    async fn receive<F: std::future::Future<Output = ()>>(
        &self,
        rx: &flume::Receiver<Event>,
        timer: impl Fn(Duration) -> F,
    ) -> Event {
        // A timed-out predecessor may still own the apartment. Wake every
        // queued receiver without waiting for that driver call to return.
        let retired = self.retired.wake.notified();
        if !self.retired.closed.load(Ordering::Acquire) {
            tokio::select! {
                biased;
                _=retired=>{},
                event=self.wait_for_event(rx,timer)=>return event,
            }
        }
        self.cancel();
        Event::Finish(Err("Device session stopped".into()))
    }
    async fn wait_for_event<F: std::future::Future<Output = ()>>(
        &self,
        rx: &flume::Receiver<Event>,
        timer: impl Fn(Duration) -> F,
    ) -> Event {
        // Progress resets the inactivity limit, so time spent actually
        // copying or enumerating a large directory does not count as a stall.
        let timeout = if self.delete.is_some() {
            Duration::from_secs(20)
        } else {
            Duration::from_secs(45)
        };
        let disconnected = |_| Event::Finish(Err("Device session ended".into()));
        if !self.stop.load(Ordering::Acquire) {
            tokio::select! {
                biased;
                _=self.wake.notified()=>{},
                event=rx.recv_async()=>return event.unwrap_or_else(disconnected),
                _=timer(timeout)=>return self.abandoned(false),
            }
        }
        // Allow cooperative cancellation to finish cleaning up partial files.
        // Progress cannot keep extending this cancellation deadline.
        let grace = timer(Duration::from_secs(2));
        tokio::pin!(grace);
        loop {
            tokio::select! {
                biased;
                _=&mut grace=>return self.abandoned(true),
                event=rx.recv_async()=>match event.unwrap_or_else(disconnected){
                    Event::Progress(..)=>continue,
                    terminal=>return terminal,
                }
            }
        }
    }
}

enum Event {
    Progress(usize, u64),
    Finish(Result<(Vec<Object>, Reply), String>),
}
struct Job {
    trail: Vec<Object>,
    descend: Vec<String>,
    request: Request,
    cancel: Arc<Operation>,
    reply: flume::Sender<Event>,
}
fn worker(device: Device, rx: flume::Receiver<Job>, retired: Arc<SessionSignal>) {
    // One apartment per open pane. Never reuse old object IDs after a
    // reconnect. A failed session is retired and refresh starts a new one.
    let mut session = None;
    while !retired.closed.load(Ordering::Acquire) {
        let Ok(job) = rx.recv() else { break };
        if retired.closed.load(Ordering::Acquire) {
            break;
        }
        if job.cancel.stop.load(Ordering::Acquire) {
            let _ = job.reply.send(Event::Finish(Err("Cancelled".into())));
            continue;
        }
        // Resolve size hints on the worker. Folder transfers stay indeterminate
        // rather than adding a second recursive walk of the device.
        if let Some(totals) = progress::totals(&job.request, &job.cancel.stop) {
            let _ = job.cancel.totals.set(totals);
        }
        let tx = job.reply.clone();
        let mut progress = Progress::new(job.cancel.stop.clone(), move |n, b| {
            let _ = tx.try_send(Event::Progress(n, b));
        });
        if let Some(monitor) = &job.cancel.delete {
            progress.track_delete(monitor.clone());
        }
        let mut trail = job.trail;
        let result = (|| -> anyhow::Result<_> {
            if session.is_none() {
                session = Some(Session::connect(&device)?);
            }
            let s = session.as_ref().unwrap();
            for name in job.descend {
                let Reply::Listing(rows) = s.execute(trail.last(), Request::List, &mut progress)?
                else {
                    anyhow::bail!("Expected a folder listing")
                };
                let mut matches = rows.into_iter().filter(|o| o.folder && o.name == name);
                let Some(next) = matches.next() else {
                    anyhow::bail!("Folder unavailable. Go up and choose the folder again.")
                };
                anyhow::ensure!(
                    matches.next().is_none(),
                    "Multiple folders have this name. Open the folder from its parent."
                );
                trail.push(next);
            }
            let result = s.execute(trail.last(), job.request, &mut progress)?;
            Ok((trail, result))
        })();
        let _ = job
            .reply
            .send(Event::Finish(result.map_err(|e| format!("{e:#}"))));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Open,
    Copy,
    Paste,
    Upload,
    Folder,
    Save,
    Create,
    Rename,
    Delete,
    ConfirmDelete,
    Confirm,
    Dismiss,
    Stop,
    Preview,
    Thumbnail,
    Refresh,
}
enum Edit {
    Create,
    Rename(Object),
    Delete(Arc<DeleteSelection>),
}

// Row indices only have meaning within the immutable listing that produced
// them. Keep the exact displayed selection through confirmation, including
// across deferred menu actions, without cloning the objects on every paint.
struct DeleteSelection {
    epoch: Arc<()>,
    indices: Vec<usize>,
}
impl DeleteSelection {
    fn capture(
        epoch: &Arc<()>,
        visible: &[usize],
        selection: &SelectionState,
    ) -> Option<Arc<Self>> {
        let indices: Vec<_> = visible
            .iter()
            .copied()
            .filter(|i| selection.selected.contains(i))
            .collect();
        (!indices.is_empty() && indices.len() == selection.selected.len()).then(|| {
            Arc::new(Self {
                epoch: epoch.clone(),
                indices,
            })
        })
    }

    fn current(&self, epoch: &Arc<()>, selection: &SelectionState) -> bool {
        Arc::ptr_eq(&self.epoch, epoch)
            && self.indices.len() == selection.selected.len()
            && self.indices.iter().all(|i| selection.selected.contains(i))
    }
}

#[derive(Default)]
pub(crate) struct PortableTools {
    pub copy: bool,
    pub rename: bool,
    pub write: bool,
    pub paste: bool,
    pub delete: bool,
}

impl App {
    pub(crate) fn update_portable_filter(&mut self, t: TabId, c: &mut Context<Self>) {
        if !self.portable.tabs.contains_key(&t) {
            return;
        }
        let Some(d) = self.tab_data_for(t) else {
            return;
        };
        let query = self
            .state
            .tab_states
            .get(&t)
            .filter(|s| s.search.active)
            .map(|s| s.search.query.trim().to_lowercase())
            .unwrap_or_default();
        let filter = Filter {
            query,
            files: d.show_files,
            folders: d.show_folders,
            order: d.folder_order,
        };
        if let Some(b) = self
            .portable
            .tabs
            .get_mut(&t)
            .filter(|b| b.ready && b.filter.as_ref() != Some(&filter))
        {
            b.project(filter);
            self.notify_pane(t, c);
        }
    }
    pub(crate) fn portable_counts(&self, t: TabId) -> (VisibleCounts, usize) {
        self.portable
            .tabs
            .get(&t)
            .map(|b| (b.counts, b.selection.selected.len()))
            .unwrap_or_default()
    }
    pub(crate) fn portable_devices(&self) -> &[Device] {
        &self.portable.devices
    }
    fn portable_path(&self, t: TabId) -> Option<&PortablePath> {
        match &self.tab_data_for(t)?.location {
            Location::Portable(p) => Some(p),
            _ => None,
        }
    }
    pub(crate) fn active_portable_device(&self, t: TabId) -> Option<&Device> {
        let p = self.portable_path(t)?;
        self.portable
            .devices
            .iter()
            .find(|d| d.id().eq_ignore_ascii_case(&p.device))
    }
    pub(crate) fn open_portable_device(
        &mut self,
        t: TabId,
        device: Device,
        _: &mut Window,
        c: &mut Context<Self>,
    ) {
        let path = PortablePath {
            device: device.id().into(),
            name: device.name,
            folders: Vec::new(),
        };
        self.navigate_to(t, Location::Portable(path), NavKind::Push);
        self.notify_pane(t, c);
        c.notify();
    }
    pub(crate) fn refresh_portable_devices(&mut self, t: TabId) {
        if self.is_pc_pane(t) || self.portable_path(t).is_some() {
            self.portable.request_discovery();
            if self
                .portable
                .tabs
                .get(&t)
                .is_some_and(|b| !b.ready && !b.waiting_for_copy && b.cancel.is_none())
            {
                self.portable.close(t);
            }
        }
    }
    pub(crate) fn pump_portable(&mut self, w: &mut Window, c: &mut Context<Self>) {
        if !self.portable.scanning && (!self.portable.scanned || self.portable.requested) {
            self.portable.scanning = true;
            self.portable.requested = false;
            let generation = self.portable.generation.clone();
            let (tx, rx) = flume::bounded(1);
            let _ = std::thread::Builder::new()
                .name("fldr-wpd-discovery".into())
                .spawn(move || {
                    let _ = tx.send(portable::devices());
                });
            c.spawn(async move |weak, c| {
                let result = rx.recv_async().await;
                let _ = weak.update(c, |a, c| {
                    if !Arc::ptr_eq(&generation, &a.portable.generation) {
                        return;
                    }
                    a.portable.scanning = false;
                    let first = !a.portable.scanned;
                    a.portable.scanned = true;
                    let mut devices = match result {
                        Ok(Ok(d)) => d,
                        other => {
                            if let Ok(Err(e)) = other {
                                tracing::warn!("WPD discovery failed: {e}");
                            }
                            c.notify();
                            return;
                        }
                    };
                    for d in &mut devices {
                        if let Some(prev) = a.portable.devices.iter().find(|old| old.same_device(d))
                        {
                            d.retain_storage_from(prev);
                        }
                    }
                    let changed = first
                        || a.portable.devices.len() != devices.len()
                        || devices
                            .iter()
                            .zip(&a.portable.devices)
                            .any(|(a, b)| !a.same_device(b) || a.name != b.name);
                    if !changed {
                        if a.portable.requested {
                            c.notify();
                        }
                        return;
                    }
                    let connected = |dev: &Device| devices.iter().any(|d| d.same_device(dev));
                    a.portable.tabs.retain(|_, b| connected(&b.device));
                    if let Some((_, payload)) = &mut a.portable.clip {
                        // Drop disconnected COM objects, but retain ownership of
                        // this generation so an older Windows cut cannot run.
                        if payload.as_ref().is_some_and(|p| !connected(&p.device)) {
                            *payload = None;
                        }
                    }
                    a.portable.devices = devices;
                    for t in a.state.all_pane_tile_ids() {
                        if a.portable_path(t).is_some() && !a.portable.tabs.contains_key(&t) {
                            a.portable.pending.insert(t);
                        }
                    }
                    a.notify_all_panes(c);
                    c.notify();
                });
            })
            .detach();
        }
        for t in std::mem::take(&mut self.portable.pending) {
            self.load_portable(t, w, c);
        }
        if let Some((t, epoch, path, paths)) = self.portable.upload.take() {
            if self.portable.tabs.get(&t).is_some_and(|b| {
                Arc::ptr_eq(&epoch, &b.epoch) && b.idle() && self.portable_path(t) == Some(&b.path)
            }) {
                self.submit_upload(t, path, paths, w, c);
            } else {
                self.toast_error("The device folder changed. Copy cancelled.".into());
            }
        }
        if let Some((payload, dest)) = self.portable.download.take() {
            self.download_portable(payload, dest, c);
        }
    }
    fn load_portable(&mut self, t: TabId, w: &mut Window, c: &mut Context<Self>) {
        let Some(path) = self.portable_path(t).cloned() else {
            return;
        };
        let Some(device) = self.active_portable_device(t).cloned() else {
            self.portable.close(t);
            return;
        };
        if self
            .portable
            .tabs
            .get(&t)
            .is_some_and(|b| !b.device.same_device(&device) || b.jobs.retired())
        {
            self.portable.close(t);
        }
        self.portable
            .workers
            .retain(|(_, worker)| worker.strong_count() > 0);
        if let Some((_, payload)) = &mut self.portable.clip {
            if payload.as_ref().is_some_and(|p| p.jobs.retired()) {
                *payload = None;
            }
        }
        let workers = &mut self.portable.workers;
        let b = self.portable.tabs.entry(t).or_insert_with(|| {
            let (tx, rx) = flume::bounded(3);
            let retired = Arc::new(SessionSignal::default());
            let jobs = Queue {
                tx,
                retired: retired.clone(),
            };
            let d = device.clone();
            // A driver may ignore cancellation. Do not leak an unlimited
            // number of blocked apartments if Refresh is pressed repeatedly.
            let blocked = workers
                .iter()
                .filter(|(id, ref_)| {
                    id.eq_ignore_ascii_case(d.id())
                        && ref_
                            .upgrade()
                            .is_some_and(|r| r.closed.load(Ordering::Acquire))
                })
                .count();
            let status = if blocked >= 2 {
                "Device is still unresponsive. Reconnect it, then refresh.".to_owned()
            } else {
                workers.push((d.id().into(), Arc::downgrade(&retired)));
                let _ = std::thread::Builder::new()
                    .name("fldr-wpd".into())
                    .spawn(move || worker(d, rx, retired));
                String::new()
            };
            Browser {
                device,
                path: path.clone(),
                jobs,
                trail: vec![],
                rows: vec![],
                visible: vec![],
                filter: None,
                counts: VisibleCounts::default(),
                selection: Default::default(),
                sort: (0, false),
                columns: 1,
                status,
                edit: None,
                delete_errors: Vec::new(),
                error_index: 0,
                input: c.new(|c| InputState::new(w, c).placeholder("Name")),
                cancel: None,
                ready: false,
                waiting_for_copy: false,
                thumb: None,
                previews: GridPreviews::default(),
                epoch: Arc::new(()),
            }
        });
        if b.jobs.tx.is_disconnected() && !b.status.is_empty() {
            return;
        }
        if b.path == path && b.cancel.is_some() {
            return;
        }
        b.stop();
        let common = b
            .trail
            .iter()
            .zip(&path.folders)
            .take_while(|(o, n)| o.name == **n)
            .count();
        b.trail.truncate(common);
        b.path = path;
        b.edit = None;
        b.delete_errors.clear();
        b.thumb = None;
        b.ready = false;
        b.rows.clear();
        b.visible.clear();
        b.filter = None;
        b.counts = VisibleCounts::default();
        b.selection.clear();
        b.epoch = Arc::new(());
        // A healthy download may legitimately run longer than a listing's
        // inactivity limit. Don't start that clock while queued behind it.
        b.waiting_for_copy = self
            .portable
            .transfer
            .as_ref()
            .is_some_and(|(op, _)| Arc::ptr_eq(&op.retired, &b.jobs.retired));
        if b.waiting_for_copy {
            b.status = "Waiting for the device copy…".into();
            self.notify_pane(t, c);
            return;
        }
        self.run_portable(t, Request::List, w, c);
    }
    fn run_portable(&mut self, t: TabId, request: Request, w: &mut Window, c: &mut Context<Self>) {
        let Some(b) = self.portable.tabs.get_mut(&t) else {
            return;
        };
        if b.cancel.is_some() {
            return;
        }
        b.previews.cancel();
        let listing = matches!(request, Request::List);
        let transfer = matches!(request, Request::Upload(_) | Request::Download(..));
        let deleting = matches!(request, Request::Delete(_));
        let cancel = Operation::new(&b.jobs.retired, deleting);
        let (reply, events) = flume::bounded(2);
        let active = b.path.clone();
        let Some(remaining) = b.path.folders.get(b.trail.len()..) else {
            // A navigation is waiting for the pane pump. Never use its new
            // object ID with the old address or accept a second command.
            self.portable.request_listing(t);
            c.notify();
            return;
        };
        let descend = remaining.to_vec();
        if !b.jobs.submit(Job {
            trail: b.trail.clone(),
            descend,
            request,
            cancel: cancel.clone(),
            reply,
        }) {
            b.ready = false;
            b.status = "Device session unavailable. Refresh to reconnect.".into();
            self.notify_pane(t, c);
            c.notify();
            return;
        }
        b.cancel = Some(cancel.clone());
        let dialog = transfer.then(|| progress::Dialog::start(self.hwnd, cancel.clone()));
        b.delete_errors.clear();
        b.status = if listing {
            "Reading folder…"
        } else if deleting {
            "Deleting and verifying…"
        } else if transfer {
            "Copying…"
        } else {
            "Working…"
        }
        .into();
        self.notify_pane(t, c);
        c.notify();
        c.spawn_in(w, async move |weak, c| loop {
            let mut event = cancel
                .receive(&events, |d| c.background_executor().timer(d))
                .await;
            if let (Some(dialog), Event::Progress(n, bytes)) = (&dialog, &event) {
                dialog.update(*n, *bytes);
            }
            let manual_image = if let Event::Finish(Ok((_, Reply::Thumbnail(bytes)))) = &mut event {
                let bytes = std::mem::take(bytes);
                c.background_executor()
                    .spawn(async move { thumbnail(bytes) })
                    .await
            } else {
                None
            };
            let done = matches!(event, Event::Finish(_));
            let accepted = weak.update_in(c, |a, w, c| {
                let current = a.portable_path(t) == Some(&active);
                let Some(b) = a.portable.tabs.get_mut(&t) else {
                    return false;
                };
                if !b
                    .cancel
                    .as_ref()
                    .is_some_and(|token| Arc::ptr_eq(token, &cancel))
                {
                    return false;
                }
                if !current {
                    b.stop();
                    b.ready = false;
                    return false;
                }
                match event {
                    Event::Progress(n, bytes) => {
                        // Enumeration heartbeats keep the deadline alive without redrawing.
                        if !transfer {
                            return true;
                        }
                        b.status = format!("{n} files · {} transferred", format_size(bytes));
                    }
                    Event::Finish(result) => {
                        b.cancel = None;
                        match result {
                            Ok((trail, Reply::Listing(rows))) => {
                                if trail.is_empty() {
                                    if let Some(device) = a
                                        .portable
                                        .devices
                                        .iter_mut()
                                        .find(|d| d.same_device(&b.device))
                                    {
                                        device.update_storage(&rows);
                                    }
                                }
                                b.install_listing(trail, rows);
                                a.scroll_handle_for(t)
                                    .scroll_to_item(0, gpui::ScrollStrategy::Top);
                                a.notify_all_panes(c);
                            }
                            Ok((
                                trail,
                                Reply::Deleted {
                                    rows,
                                    deleted,
                                    failed,
                                },
                            )) => {
                                b.install_listing(trail, rows);
                                b.status = match (deleted, failed.len()) {
                                    (1, 0) => "Permanently deleted 1 item.".into(),
                                    (n, 0) => format!("Permanently deleted {n} items."),
                                    (n, issues) => {
                                        format!("Deleted {n} · {issues} failed or unverified")
                                    }
                                };
                                b.selection.selected =
                                    portable::failed_delete_indices(&b.rows, &failed)
                                        .into_iter()
                                        .collect();
                                b.delete_errors = failed;
                                b.error_index = 0;
                                a.notify_all_panes(c);
                            }
                            Ok((_, Reply::Done)) => {
                                a.load_portable(t, w, c);
                            }
                            Ok((_, Reply::Preview(dir, path))) => {
                                b.status.clear();
                                if a.state.focused_tile == t {
                                    a.preview_portable_file(t, dir, path, w, c);
                                }
                            }
                            Ok((_, Reply::Thumbnail(_))) => {
                                b.thumb = manual_image;
                                if let Some(image) = &b.thumb {
                                    a.thumb_textures.retire_image(image);
                                }
                                b.status = if b.thumb.is_none() {
                                    "Thumbnail unavailable".into()
                                } else {
                                    String::new()
                                };
                            }
                            Err(e) => {
                                b.status = if let Some(monitor) = &cancel.delete {
                                    tracing::warn!(
                                        stage = monitor.stage(),
                                        "WPD deletion not verified"
                                    );
                                    if monitor.submitted() {
                                        format!(
                                            "{e}. Deletion unverified. Refresh before retrying."
                                        )
                                    } else {
                                        format!("{e}. Refresh to reconnect.")
                                    }
                                } else if e == "Cancelled" {
                                    "Cancelled. Refresh to check for completed items.".into()
                                } else if transfer {
                                    format!(
                                        "{e}. Sources kept. Check completed items before retrying."
                                    )
                                } else {
                                    format!(
                                        "{e}. Check the connection, unlock the device and refresh."
                                    )
                                };
                                if deleting {
                                    if let Some((_, payload)) = &mut a.portable.clip {
                                        if payload.as_ref().is_some_and(|p| {
                                            Arc::ptr_eq(&p.jobs.retired, &cancel.retired)
                                        }) {
                                            *payload = None;
                                        }
                                    }
                                }
                                if listing
                                    || deleting
                                    || b.jobs.retired()
                                    || b.jobs.tx.is_disconnected()
                                {
                                    b.invalidate();
                                }
                                a.portable.request_discovery();
                            }
                        }
                    }
                }
                a.notify_pane(t, c);
                c.notify();
                true
            });
            if done || !matches!(accepted, Ok(true)) {
                break;
            }
        })
        .detach();
    }

    pub(crate) fn clear_portable_clip(&mut self) {
        self.portable.clear_clip();
    }
    pub(crate) fn has_portable_clip(&self) -> bool {
        self.portable
            .clip
            .as_ref()
            .is_some_and(|(s, _)| *s != 0 && *s == clipboard::sequence())
    }
    pub(crate) fn try_portable_paste(&mut self, dest: &std::path::Path) -> bool {
        if !self.has_portable_clip() {
            return false;
        }
        if !portable_local_path(dest)
            || self.portable.transfer.is_some()
            || self.portable.download.is_some()
        {
            self.toast_error(
                "Choose a writable local folder and wait for the current copy to finish.".into(),
            );
            return true;
        }
        if let Some((_, Some(payload))) = &self.portable.clip {
            self.portable.download = Some((payload.clone(), dest.to_owned()));
        } else {
            self.toast_error(
                "Device disconnected. Reconnect it and copy the selection again.".into(),
            );
        }
        true
    }
    pub(crate) fn portable_drop(
        &mut self,
        dest: PathBuf,
        drag: &PortableDrag,
        c: &mut Context<Self>,
    ) {
        let Some(b) = self.portable.tabs.get(&drag.0).filter(|b| {
            self.portable_path(drag.0) == Some(&b.path)
                && Arc::ptr_eq(&drag.1, &b.epoch)
                && b.selection.selected.contains(&drag.2)
        }) else {
            return;
        };
        if let Some(payload) = b.payload() {
            self.download_portable(payload, dest, c);
        }
    }
    fn download_portable(&mut self, payload: Payload, dest: PathBuf, c: &mut Context<Self>) {
        if !portable_local_path(&dest)
            || !self
                .portable
                .devices
                .iter()
                .any(|d| d.same_device(&payload.device))
        {
            self.toast_error("Choose an available local folder and reconnect the phone.".into());
            return;
        }
        if self.portable.transfer.is_some() {
            self.toast_info("A device copy is already running.".into());
            return;
        }
        if self
            .portable
            .tabs
            .values()
            .any(|b| Arc::ptr_eq(&b.jobs.retired, &payload.jobs.retired) && b.cancel.is_some())
        {
            self.toast_info("Wait for the device operation to finish.".into());
            return;
        }
        for b in self
            .portable
            .tabs
            .values_mut()
            .filter(|b| Arc::ptr_eq(&b.jobs.retired, &payload.jobs.retired))
        {
            b.previews.cancel();
        }
        let stop = Operation::new(&payload.jobs.retired, false);
        let (reply, rx) = flume::bounded(2);
        let job = Job {
            trail: vec![payload.parent],
            descend: vec![],
            request: Request::Download(payload.items, dest.clone()),
            cancel: stop.clone(),
            reply,
        };
        if !payload.jobs.submit(job) {
            self.toast_error("The device is unavailable. Copy the selection again.".into());
            return;
        }
        self.portable.transfer = Some((stop.clone(), "Copying from device…".into()));
        let dialog = progress::Dialog::start(self.hwnd, stop.clone());
        self.notify_all_panes(c);
        c.notify();
        c.spawn(async move |weak, c| loop {
            let event = stop
                .receive(&rx, |d| c.background_executor().timer(d))
                .await;
            if let Event::Progress(n, bytes) = &event {
                dialog.update(*n, *bytes);
            }
            let done = matches!(event, Event::Finish(_));
            let alive = weak.update(c, |a, c| {
                if !a
                    .portable
                    .transfer
                    .as_ref()
                    .is_some_and(|(current, _)| Arc::ptr_eq(current, &stop))
                {
                    return false;
                }
                match event {
                    Event::Progress(n, bytes) => {
                        a.portable.transfer = Some((
                            stop.clone(),
                            format!("{n} files · {} transferred", format_size(bytes)),
                        ))
                    }
                    Event::Finish(result) => {
                        a.portable.transfer = None;
                        for (&tab, b) in &mut a.portable.tabs {
                            if !Arc::ptr_eq(&b.jobs.retired, &stop.retired) {
                                continue;
                            }
                            if b.jobs.retired() {
                                b.invalidate();
                                b.status = "Device copy interrupted. Refresh to reconnect.".into();
                            } else if b.waiting_for_copy {
                                a.portable.pending.insert(tab);
                            }
                        }
                        match result {
                            Ok(_) => a.toast_info("Device copy complete".into()),
                            Err(e) => a.toast_error(format!(
                                "{e}. Sources kept. Check completed items before retrying."
                            )),
                        }
                        let targets: Vec<_> = a
                            .state
                            .all_pane_tile_ids()
                            .into_iter()
                            .filter(|&t| {
                                a.tab_data_for(t).and_then(|p| p.location.fs_dir())
                                    == Some(dest.as_path())
                            })
                            .collect();
                        a.process_actions(targets.into_iter().map(Action::Refresh));
                    }
                }
                a.notify_all_panes(c);
                c.notify();
                true
            });
            if done || !matches!(alive, Ok(true)) {
                break;
            }
        })
        .detach();
    }
    pub(crate) fn portable_upload(&mut self, path: &PortablePath, paths: Vec<PathBuf>) {
        self.queue_portable_upload(None, path, paths);
    }
    fn queue_portable_upload(
        &mut self,
        source: Option<TabId>,
        path: &PortablePath,
        paths: Vec<PathBuf>,
    ) {
        if !portable_upload_allowed(path, &paths, false) {
            self.toast_error("Choose local files and a storage folder.".into());
            return;
        }
        if self.portable.upload.is_some() {
            self.toast_error("A device copy is already queued.".into());
            return;
        }
        // Paste and pickers have a known destination tab. A native drop with
        // only a display path cannot safely disambiguate duplicate object names.
        let parent = path.at_depth(path.folders.len() - 1);
        let mut candidates = self.portable.tabs.iter().filter(|(t, b)| {
            source.is_none_or(|id| id == **t)
                && self.portable_path(**t) == Some(&b.path)
                && (b.path == *path
                    || (source.is_none()
                        && b.path == parent
                        && b.rows.iter().any(|o| o.folder && o.name == path.label())))
        });
        let Some((&t, b)) = candidates.next() else {
            self.toast_error("The destination folder is unavailable.".into());
            return;
        };
        if candidates.next().is_some() {
            self.toast_error(
                "Open the destination and use Paste to choose the correct device folder.".into(),
            );
            return;
        }
        if !b.idle()
            || self
                .portable
                .transfer
                .as_ref()
                .is_some_and(|(op, _)| Arc::ptr_eq(&op.retired, &b.jobs.retired))
        {
            self.toast_error("Wait for the device to finish.".into());
            return;
        }
        self.portable.upload = Some((t, b.epoch.clone(), path.clone(), paths));
        self.dirty_panes.insert(t);
    }
    fn submit_upload(
        &mut self,
        t: TabId,
        path: PortablePath,
        paths: Vec<PathBuf>,
        w: &mut Window,
        c: &mut Context<Self>,
    ) {
        if self.portable_path(t) != Some(&path) {
            let Some(b) = self.portable.tabs.get_mut(&t) else {
                return;
            };
            if path.folders.is_empty() || b.path != path.at_depth(path.folders.len() - 1) {
                return;
            }
            let mut children = b.rows.iter().filter(|o| o.folder && o.name == path.label());
            let Some(child) = children.next().cloned() else {
                return;
            };
            if children.next().is_some() {
                self.toast_error("Open the destination folder before dropping files.".into());
                return;
            }
            b.trail.push(child);
            self.navigate_to(t, Location::Portable(path.clone()), NavKind::Push);
            self.portable.pending.remove(&t);
            let Some(b) = self.portable.tabs.get_mut(&t) else {
                return;
            };
            b.path = path;
            b.ready = false;
            b.rows.clear();
            b.visible.clear();
            b.filter = None;
            b.counts = VisibleCounts::default();
            b.selection.clear();
            b.epoch = Arc::new(());
        }
        self.run_portable(t, Request::Upload(paths), w, c);
    }

    pub(crate) fn portable_tools(&self, t: TabId) -> PortableTools {
        let Some(b) = self
            .portable
            .tabs
            .get(&t)
            .filter(|b| b.idle() && self.portable_path(t) == Some(&b.path))
        else {
            return Default::default();
        };
        let write = !b.trail.is_empty()
            && !self
                .portable
                .transfer
                .as_ref()
                .is_some_and(|(op, _)| Arc::ptr_eq(&op.retired, &b.jobs.retired));
        let selected = write
            && !b.selection.selected.is_empty()
            && b.selection
                .selected
                .iter()
                .all(|&i| b.rows.get(i).is_some_and(|o| !o.storage));
        let single = selected && b.selection.selected.len() == 1;
        PortableTools {
            copy: selected,
            rename: single,
            write,
            paste: write && self.can_paste_local_to_portable(),
            delete: single || (selected && b.selection.selected.iter().all(|&i| !b.rows[i].folder)),
        }
    }
    pub(crate) fn portable_tool(
        &mut self,
        t: TabId,
        id: &str,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> bool {
        if self.portable_path(t).is_none() {
            return false;
        }
        let cmd = match id {
            "copy" => Command::Copy,
            "paste" => Command::Paste,
            "rename" => Command::Rename,
            "new-folder" => Command::Create,
            "delete" => Command::Delete,
            _ => return false,
        };
        self.portable_command(t, cmd, w, c);
        true
    }
    fn portable_command(&mut self, t: TabId, cmd: Command, w: &mut Window, c: &mut Context<Self>) {
        use Command::*;
        if cmd == Refresh {
            self.process_actions([Action::Refresh(t)]);
            self.notify_pane(t, c);
            c.notify();
            return;
        }
        let path = self.portable_path(t).cloned();
        if matches!(cmd, Delete | ConfirmDelete)
            && self.portable.tabs.values().any(|other| {
                path.as_ref()
                    .is_some_and(|p| p.device.eq_ignore_ascii_case(&other.path.device))
                    && other.cancel.as_ref().is_some_and(|op| op.delete.is_some())
            })
        {
            self.toast_info("Wait for device deletion to finish.".into());
            return;
        }
        let tools = self.portable_tools(t);
        let Some(b) = self
            .portable
            .tabs
            .get_mut(&t)
            .filter(|b| Some(&b.path) == path.as_ref())
        else {
            return;
        };
        if cmd == Stop {
            if let Some(stop) = &b.cancel {
                stop.cancel();
                b.status = "Cancelling…".into();
                self.notify_pane(t, c);
                c.notify();
            }

            return;
        }
        if self
            .portable
            .transfer
            .as_ref()
            .is_some_and(|(op, _)| Arc::ptr_eq(&op.retired, &b.jobs.retired))
            && matches!(
                cmd,
                Confirm
                    | ConfirmDelete
                    | Delete
                    | Create
                    | Rename
                    | Upload
                    | Folder
                    | Paste
                    | Preview
                    | Thumbnail
                    | Open
            )
        {
            self.toast_info("Wait for the device copy to finish.".into());
            return;
        }
        if !b.idle() && !matches!(cmd, Confirm | ConfirmDelete | Dismiss) {
            return;
        }
        let single = if b.selection.selected.len() == 1 {
            b.selection
                .selected
                .iter()
                .next()
                .and_then(|&i| b.rows.get(i))
                .cloned()
        } else {
            None
        };
        match cmd {
            Open | Preview | Thumbnail => {
                let Some(o) = single else { return };
                if o.folder {
                    if cmd != Open {
                        return;
                    }
                    let mut next = b.path.clone();
                    next.folders.push(o.name.clone());
                    b.trail.push(o);
                    self.navigate_to(t, Location::Portable(next), NavKind::Push);
                } else {
                    self.run_portable(
                        t,
                        if cmd == Thumbnail {
                            Request::Thumbnail(o)
                        } else {
                            Request::Preview(o)
                        },
                        w,
                        c,
                    );
                }
            }
            Copy => {
                let Some(payload) = b.payload() else { return };
                let seq = clipboard::sequence();
                if seq == 0 {
                    self.toast_error("Clipboard unavailable".into());
                    return;
                }
                self.clear_other_clips_for_portable();
                self.portable.clip = Some((seq, Some(payload)));
                self.toast_info("Copied in FLDR. Paste in a local folder.".into());
                self.notify_all_panes(c);
            }
            Paste if tools.paste => {
                let seq = clipboard::sequence();
                let paths = clipboard::get_clipboard_files();
                match paths {
                    Some(files)
                        if !files.preferred_move && seq != 0 && seq == clipboard::sequence() =>
                    {
                        self.queue_portable_upload(Some(t), &path.unwrap(), files.paths);
                    }
                    _ => self.toast_error(
                        "Use Copy with local files. Moving files to this device is unavailable."
                            .into(),
                    ),
                }
            }
            Upload | Folder | Save if tools.write => {
                let epoch = b.epoch.clone();
                let payload = b.payload();
                c.spawn_in(w, async move |weak, c| {
                    let dialog = rfd::AsyncFileDialog::new();
                    let paths = if cmd == Upload {
                        dialog.pick_files().await.map(|v| {
                            v.into_iter()
                                .map(|f| f.path().to_owned())
                                .collect::<Vec<_>>()
                        })
                    } else {
                        dialog
                            .pick_folder()
                            .await
                            .map(|f| vec![f.path().to_owned()])
                    };
                    if let Some(paths) = paths {
                        let _ = weak.update_in(c, |a, _, c| {
                            if a.portable_path(t) != path.as_ref()
                                || !a
                                    .portable
                                    .tabs
                                    .get(&t)
                                    .is_some_and(|b| Arc::ptr_eq(&epoch, &b.epoch) && b.idle())
                            {
                                return;
                            }
                            if cmd == Save {
                                if let Some(p) = payload {
                                    a.download_portable(p, paths[0].clone(), c);
                                }
                            } else {
                                a.queue_portable_upload(Some(t), &path.unwrap(), paths);
                                c.notify();
                            }
                        });
                    }
                })
                .detach();
            }
            Create | Rename | Delete if tools.write => {
                let mut initial = String::new();
                b.edit = Some(match cmd {
                    Create => Edit::Create,
                    Rename if tools.rename => {
                        let o = single.unwrap();
                        initial = o.name.clone();
                        Edit::Rename(o)
                    }
                    Delete if tools.delete => {
                        let Some(snapshot) =
                            DeleteSelection::capture(&b.epoch, &b.visible, &b.selection)
                        else {
                            return;
                        };
                        Edit::Delete(snapshot)
                    }
                    Delete if tools.copy => {
                        self.toast_info("Select files only, or one empty folder.".into());
                        return;
                    }
                    _ => return,
                });
                if cmd == Delete {
                    w.focus(&self.focus_handle, c);
                } else {
                    b.input.update(c, |s, c| {
                        s.set_value(initial, w, c);
                        s.focus(w, c);
                    });
                }
            }
            ConfirmDelete => {
                let Some(Edit::Delete(snapshot)) = &b.edit else {
                    return;
                };
                if !b.ready
                    || b.cancel.is_some()
                    || b.jobs.retired()
                    || b.trail.is_empty()
                    || !snapshot.current(&b.epoch, &b.selection)
                {
                    b.edit = None;
                    self.toast_info("Selection changed. Select the items again.".into());
                } else {
                    let items = snapshot
                        .indices
                        .iter()
                        .map(|&i| b.rows[i].clone())
                        .collect();
                    b.edit = None;
                    w.focus(&self.focus_handle, c);
                    self.run_portable(t, Request::Delete(items), w, c);
                }
            }
            Confirm => {
                let name = b.input.read(c).value().to_string();
                let Some(edit) = b.edit.take() else { return };
                let request = match edit {
                    Edit::Create => Request::Create(name),
                    Edit::Rename(o) => Request::Rename(o, name),
                    Edit::Delete(_) => return,
                };
                w.focus(&self.focus_handle, c);
                self.run_portable(t, request, w, c);
            }
            Dismiss => {
                b.edit = None;
                b.thumb = None;
                w.focus(&self.focus_handle, c);
            }
            _ => {}
        }
        self.notify_pane(t, c);
        c.notify();
    }
    pub(crate) fn portable_type_select(&mut self, t: TabId, seed: String, c: &mut Context<Self>) {
        let Some(b) = self.portable.tabs.get_mut(&t).filter(|b| b.idle()) else {
            return;
        };
        let seed = seed.to_lowercase();
        if let Some((pos, &i)) = b
            .visible
            .iter()
            .enumerate()
            .find(|(_, i)| b.rows[**i].name.to_lowercase().starts_with(&seed))
        {
            b.selection.select(i, &b.visible, false, false);
            let row = pos / b.columns.max(1);
            self.scroll_handle_for(t)
                .scroll_to_item(row, gpui::ScrollStrategy::Nearest);
            self.notify_pane(t, c);
            c.notify();
        }
    }

    // GPUI dispatches the FLDR Escape binding before raw key listeners.
    // Leave higher-priority overlays and other tabs to their usual handlers.
    pub(crate) fn dismiss_portable_delete(
        &mut self,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> bool {
        let t = self.state.focused_tile;
        if self.modal_overlay_active()
            || self.ctx_menu.is_some()
            || !self.portable.tabs.get(&t).is_some_and(|b| {
                self.portable_path(t) == Some(&b.path) && matches!(b.edit, Some(Edit::Delete(_)))
            })
        {
            return false;
        }
        self.portable_command(t, Command::Dismiss, w, c);
        true
    }

    pub(crate) fn portable_key(
        &mut self,
        ev: &KeyDownEvent,
        text: bool,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> bool {
        let t = self.state.focused_tile;
        let k = &ev.keystroke;
        if k.modifiers.alt || k.modifiers.platform {
            return false;
        }
        if let Some(claim) = self.active_claim() {
            if !matches!(claim, crate::ui::overlay_focus::OverlayClaim::SearchFilter)
                || text
                || !matches!(k.key.as_str(), "enter" | "up" | "down")
            {
                return false;
            }
        }
        if !self
            .portable
            .tabs
            .get(&t)
            .is_some_and(|b| self.portable_path(t) == Some(&b.path))
        {
            return false;
        }
        let Some(b) = self.portable.tabs.get_mut(&t) else {
            return false;
        };
        if let Some(edit) = &b.edit {
            match k.key.as_str() {
                "escape" => self.portable_command(t, Command::Dismiss, w, c),
                "enter" if !matches!(edit, Edit::Delete(_)) => {
                    self.portable_command(t, Command::Confirm, w, c)
                }
                _ => return false,
            }
            return true;
        }
        if text {
            return false;
        }
        let cmd = match (k.modifiers.control, k.key.as_str()) {
            (true, "a") => {
                b.selection.toggle_all_visible(&b.visible);
                self.notify_pane(t, c);
                c.notify();
                return true;
            }
            (true, "c") => Command::Copy,
            (true, "v") => Command::Paste,
            (true, "n") if k.modifiers.shift => Command::Create,
            (false, "delete") => Command::Delete,
            (false, "f2") => Command::Rename,
            (false, "enter") => Command::Open,
            (false, "space") => Command::Preview,
            (false, "escape") if b.cancel.is_some() => Command::Stop,
            (false, "escape") => {
                b.selection.clear();
                Command::Dismiss
            }
            (false, "up" | "down" | "left" | "right" | "home" | "end") if !b.visible.is_empty() => {
                let pos = b
                    .selection
                    .keyboard_cursor
                    .or(b.selection.last_clicked_index)
                    .and_then(|i| b.visible.iter().position(|&v| v == i));
                let cols = b.columns.max(1);
                let last = b.visible.len() - 1;
                let idx = match k.key.as_str() {
                    "home" => 0,
                    "end" => last,
                    _ if pos.is_none() => 0,
                    "up" => pos.unwrap().saturating_sub(cols),
                    "down" => (pos.unwrap() + cols).min(last),
                    "left" => pos.unwrap().saturating_sub(1),
                    _ => (pos.unwrap() + 1).min(last),
                };
                b.selection
                    .navigate(b.visible[idx], &b.visible, k.modifiers.shift, false, None);
                self.scroll_handle_for(t)
                    .scroll_to_item(idx / cols, gpui::ScrollStrategy::Nearest);
                self.notify_pane(t, c);
                c.notify();
                return true;
            }
            _ => return false,
        };
        self.portable_command(t, cmd, w, c);
        true
    }

    // One visible image at a time on the existing WPD apartment. Nothing is
    // scheduled for the rest of the directory or for hidden tabs.
    fn request_device_image(
        &mut self,
        t: TabId,
        epoch: &Arc<()>,
        pos: usize,
        viewport: std::ops::Range<usize>,
        c: &mut Context<Self>,
    ) {
        if self.state.settings.eco_mode && self.eco_cleared {
            return;
        }
        let Some(b) =
            self.portable.tabs.get_mut(&t).filter(|b| {
                b.idle() && Arc::ptr_eq(epoch, &b.epoch) && b.previews.pending.is_none()
            })
        else {
            return;
        };
        if self
            .portable
            .transfer
            .as_ref()
            .is_some_and(|(op, _)| Arc::ptr_eq(&op.retired, &b.jobs.retired))
        {
            return;
        }
        let Some(&i) = b.visible.get(pos) else { return };
        let key = b.previews.key(i);
        if self.thumb_textures.contains_key(&key) || !b.previews.begin(i, pos, viewport) {
            return;
        }
        let op = Operation::new(&b.jobs.retired, false);
        let (reply, rx) = flume::bounded(2);
        let job = Job {
            trail: b.trail.last().cloned().into_iter().collect(),
            descend: vec![],
            request: Request::GridThumbnail(b.rows[i].clone(), b.previews.budget.clone()),
            cancel: op.clone(),
            reply,
        };
        if !b.jobs.submit(job) {
            return;
        }
        b.previews.pending = Some(op.clone());
        let generation = b.previews.generation;
        c.spawn(async move |weak, c| {
            let bytes = loop {
                match op.receive(&rx, |d| c.background_executor().timer(d)).await {
                    Event::Progress(..) => continue,
                    Event::Finish(Ok((_, Reply::Thumbnail(data)))) => break Some(data),
                    _ => break None,
                }
            };
            let image = if let Some(data) = bytes.filter(|_| !op.stop.load(Ordering::Acquire)) {
                c.background_executor()
                    .spawn(async move { thumbnail(data) })
                    .await
            } else {
                None
            };
            let _ = weak.update(c, |a, c| {
                let Some(b) = a.portable.tabs.get_mut(&t).filter(|b| {
                    b.previews.generation == generation
                        && b.previews
                            .pending
                            .as_ref()
                            .is_some_and(|p| Arc::ptr_eq(p, &op))
                }) else {
                    return;
                };
                b.previews.pending = None;
                if b.jobs.retired() && b.cancel.is_none() {
                    b.invalidate();
                    b.status = "Device stopped responding. Refresh to reconnect.".into();
                } else if op.stop.load(Ordering::Acquire)
                    || (a.state.settings.eco_mode && a.eco_cleared)
                {
                    b.previews.attempted.remove(&i);
                } else {
                    use crate::ui::thumbs::ThumbState;
                    let state = image.map(ThumbState::Ready).unwrap_or_else(|| {
                        ThumbState::Missing(
                            std::time::Instant::now() + crate::ui::thumbs::THUMB_RETRY_DELAY,
                        )
                    });
                    a.thumb_textures.insert(key, state);
                }
                a.notify_pane(t, c);
                c.notify();
            });
        })
        .detach();
    }

    pub(crate) fn portable_transfer_bar(&self, c: &gpui::App) -> Option<AnyElement> {
        let (stop, status) = self.portable.transfer.as_ref()?;
        let stop = stop.clone();
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .bg(c.theme().background)
                .px_2()
                .gap_2()
                .text_sm()
                .child(div().flex_1().truncate().child(status.clone()))
                .child(
                    Button::new("stop-device-copy")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(move |_, _, _| stop.cancel()),
                )
                .into_any_element(),
        )
    }
    pub(crate) fn render_portable_pane(
        &mut self,
        t: TabId,
        path: PortablePath,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> AnyElement {
        use crate::ui::drag_hover::{
            DragHoverCommand, DragHoverDropCommand, DragHoverId, DragHoverKind, DragHoverTarget,
        };
        use Command::*;
        self.pending_drag_hover_targets.retain(|e|!matches!(e.id,DragHoverId::Folder(id,_)|DragHoverId::Column(id,_)|DragHoverId::Breadcrumb(id,_)|DragHoverId::Chrome(_,id) if id==t));
        let view = c.entity();
        let fg = c.theme().foreground;
        let muted = c.theme().muted_foreground;
        let border = c.theme().border;
        let button = |label: &'static str, cmd: Command| {
            Button::new(label)
                .ghost()
                .small()
                .label(label)
                .on_click(c.listener(move |a, _, w, c| a.portable_command(t, cmd, w, c)))
        };
        let mut body = v_flex()
            .id(("device-pane", t.0))
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .text_color(fg)
            .on_prepaint_child(crate::ui::root::pane_bounds_recorder(t, &view))
            .on_prepaint_child(crate::ui::root::zone_recorder(t, &view))
            .on_mouse_down(
                MouseButton::Left,
                c.listener(move |a, _, _, c| {
                    a.activate_tab(t);
                    if let Some(b) = a.portable.tabs.get_mut(&t).filter(|b| b.idle()) {
                        b.selection.clear();
                        b.thumb = None;
                    }
                    a.notify_pane(t, c);
                    c.notify();
                }),
            )
            .child(self.render_crumb_strip(t, &view, fg, muted, border, border, c));
        let width = self
            .state
            .tab_states
            .get(&t)
            .map_or(400., |s| s.last_pane_width);
        let mode = self
            .tab_data_for(t)
            .map(|tab| tab.view_mode.clone())
            .unwrap_or_default();
        let grid = mode == ViewMode::Grid;
        let details = !matches!(mode, ViewMode::Grid | ViewMode::List);
        let zoom = self.state.settings.global_zoom;
        let tile = self
            .tab_data_for(t)
            .map_or(96., |tab| tab.thumbnail_size.clamp(64., 384.))
            * zoom;
        let columns = if grid {
            ((width / (tile + 32. * zoom)) as usize).max(1)
        } else {
            1
        };
        let height = if grid {
            tile + 34. * zoom
        } else {
            crate::ui::typography::row_height(24., self.state.settings.font_size) * zoom
        };
        let inset = selection::inset(grid, zoom);
        let scroll = self.scroll_handle_for(t);
        let Some(b) = self.portable.tabs.get_mut(&t).filter(|b| b.path == path) else {
            let message = if self.portable.scanning || !self.portable.scanned {
                "Looking for devices…"
            } else {
                "Device unavailable. Reconnect it, unlock it and select File transfer."
            };
            return body
                .child(
                    h_flex()
                        .p_3()
                        .gap_2()
                        .text_sm()
                        .text_color(muted)
                        .child(message)
                        .child(button("Refresh", Refresh)),
                )
                .into_any_element();
        };
        if !grid || (self.state.settings.eco_mode && self.eco_cleared) {
            b.previews.cancel();
            b.previews.attempted.clear();
        }
        b.columns = columns;
        let epoch = b.epoch.clone();
        // Keep destructive confirmation away from toolbar tooltips and the
        // menu that opened it. The backdrop belongs only to this pane.
        let mut confirmation = None;
        if let Some(Edit::Delete(target)) = &b.edit {
            let count = target.indices.len();
            let folder = count == 1 && b.rows[target.indices[0]].folder;
            let summary = if count == 1 {
                let item = &b.rows[target.indices[0]];
                let kind = if folder { "folder" } else { "file" };
                format!("1 {kind} · {}", item.name)
            } else {
                format!("{count} selected files")
            };
            let expected = target.clone();
            let confirm = Button::new("confirm-device-delete")
                .danger()
                .label("Delete permanently")
                .on_click(c.listener(move |a, event, w, c| {
                    if w.is_window_active()
                        && crate::ui::overlays::fresh_delete_click(event)
                        && a.portable.tabs.get(&t).is_some_and(|b| {
                            matches!(&b.edit, Some(Edit::Delete(current)) if Arc::ptr_eq(&expected, current))
                        })
                    {
                        a.portable_command(t, ConfirmDelete, w, c);
                    }
                }));
            let panel = v_flex()
                .w(px(420.))
                .max_w_full()
                .bg(c.theme().popover)
                .text_color(c.theme().popover_foreground)
                .border_1()
                .border_color(border)
                .rounded_lg()
                .shadow_lg()
                .p_4()
                .gap_3()
                .occlude()
                .on_any_mouse_down(|_, _, c| c.stop_propagation())
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("Delete permanently from device?"),
                )
                .child(div().text_sm().truncate().child(summary))
                .child(div().text_sm().text_color(muted).child(if folder {
                    "Only empty folders can be deleted. This action cannot be undone."
                } else {
                    "This action cannot be undone."
                }))
                .child(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .child(button("Cancel", Dismiss))
                        .child(confirm),
                );
            confirmation = Some(
                v_flex()
                    .id(("device-delete", t.0))
                    .absolute()
                    .inset_0()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .bg(gpui::hsla(0., 0., 0., 0.32))
                    .occlude()
                    .on_any_mouse_down(c.listener(move |a, ev: &gpui::MouseDownEvent, w, c| {
                        c.stop_propagation();
                        if ev.button == MouseButton::Left {
                            a.portable_command(t, Dismiss, w, c);
                        }
                    }))
                    .child(panel),
            );
        } else if let Some(edit) = &b.edit {
            let bar = h_flex()
                .gap_2()
                .px_2()
                .py_1()
                .text_sm()
                .on_mouse_down(MouseButton::Left, |_, _, c| c.stop_propagation())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(crate::ui::text_input::bordered(&b.input)),
                )
                .child(button(
                    if matches!(edit, Edit::Create) {
                        "Create"
                    } else {
                        "Rename"
                    },
                    Confirm,
                ));
            body = body.child(bar.child(button("Cancel", Dismiss)));
        }
        if let Some(data) = &b.thumb {
            body = body.child(
                img(data.clone())
                    .size(px(128.))
                    .object_fit(gpui::ObjectFit::Contain),
            );
        }
        // Show one complete failure at a time even for very large selections.
        if let Some((item, reason)) = b.delete_errors.get(b.error_index) {
            let total = b.delete_errors.len();
            let message = format!("{} — {reason}", item.name);
            let controls = h_flex()
                .gap_2()
                .child(format!("Issue {} of {total}", b.error_index + 1))
                .when(total > 1, |bar| {
                    bar.child(
                        Button::new("next-device-error")
                            .ghost()
                            .small()
                            .label("Next")
                            .on_click(c.listener(move |a, _, _, c| {
                                if let Some(b) = a.portable.tabs.get_mut(&t) {
                                    if !b.delete_errors.is_empty() {
                                        b.error_index = (b.error_index + 1) % b.delete_errors.len();
                                        a.notify_pane(t, c);
                                    }
                                }
                            })),
                    )
                })
                .child(
                    Button::new("close-device-errors")
                        .ghost()
                        .small()
                        .label("Close")
                        .on_click(c.listener(move |a, _, _, c| {
                            if let Some(b) = a.portable.tabs.get_mut(&t) {
                                b.delete_errors.clear();
                                a.notify_pane(t, c);
                            }
                        })),
                );
            body = body.child(
                v_flex()
                    .px_2()
                    .text_sm()
                    .on_mouse_down(MouseButton::Left, |_, _, c| c.stop_propagation())
                    .child(controls)
                    .child(
                        div()
                            .id(("device-error", t.0))
                            .max_h(px(80.))
                            .overflow_y_scroll()
                            .child(message),
                    ),
            );
        }
        let status = b.status.clone();
        let busy = b.cancel.is_some();
        let stop_label = if b.cancel.as_ref().is_some_and(|op| op.delete.is_some()) {
            "Stop remaining"
        } else {
            "Cancel"
        };
        let reconnect = !busy && !b.ready && !b.waiting_for_copy;
        let count = b.visible.len();
        if details && b.ready {
            let mut header = h_flex()
                .w_full()
                .pl_2()
                .border_b_1()
                .border_color(border)
                .text_xs()
                .text_color(muted)
                .h(px(25. * zoom))
                .flex_none();
            for (i, label) in ["Name", "Size", "Modified"].into_iter().enumerate() {
                if i == 2 && width < 460. * zoom {
                    continue;
                }
                let col = i as u8;
                let arrow = if b.sort.0 == col {
                    if b.sort.1 {
                        "  ↓"
                    } else {
                        "  ↑"
                    }
                } else {
                    ""
                };
                header = header.child(
                    div()
                        .id(("device-column", i))
                        .cursor_pointer()
                        .min_w_0()
                        .when(i == 0, |d| d.flex_1())
                        .when(i != 0, |d| d.w(px(if i == 1 { 110. } else { 175. } * zoom)))
                        .child(format!("{label}{arrow}"))
                        .on_mouse_down(MouseButton::Left, |_, _, c| c.stop_propagation())
                        .on_click(c.listener(move |a, _, _, c| {
                            if let Some(b) = a.portable.tabs.get_mut(&t).filter(|b| b.idle()) {
                                b.sort = (col, b.sort.0 == col && !b.sort.1);
                                b.reorder();
                                b.epoch = Arc::new(());
                                a.notify_pane(t, c);
                                c.notify();
                            }
                        })),
                );
            }
            body = body.child(header);
        }
        if b.ready && count == 0 {
            body = body.child(div().p_3().text_sm().text_color(muted).child(
                if b.rows.is_empty() {
                    "This folder is empty."
                } else {
                    "No matching items."
                },
            ));
        }
        let menu = view.clone();
        let menu_epoch = epoch.clone();
        let background_epoch = epoch.clone();
        let list = gpui::uniform_list(
            ("device-files", t.0),
            count.div_ceil(columns),
            move |range, _, cx| {
                // Smooth wheel frames can move the list under a stationary pointer.
                if view
                    .read(cx)
                    .rubber
                    .as_ref()
                    .is_some_and(|r| r.portable.is_some())
                {
                    view.update(cx, |a, c| a.refresh_portable_marquee(t, columns, inset, c));
                }
                let a = view.read(cx);
                let Some(b) = a
                    .portable
                    .tabs
                    .get(&t)
                    .filter(|b| Arc::ptr_eq(&epoch, &b.epoch))
                else {
                    return vec![];
                };
                let theme = cx.theme();
                let (accent, ink) = super::portable_art::selection(a, t, theme);
                let viewport = range.start * columns..(range.end * columns).min(count);
                let show_thumbnails = grid && !(a.state.settings.eco_mode && a.eco_cleared);
                let hover = theme.list_hover;
                range
                    .map(|r| {
                        let mut row = h_flex().w_full().h(px(height));
                        for pos in r * columns..((r + 1) * columns).min(count) {
                            let i = b.visible[pos];
                            let o = &b.rows[i];
                            let selected = b.selection.selected.contains(&i);
                            let key = super::portable_art::wants_thumbnail(o, show_thumbnails)
                                .then(|| b.previews.key(i));
                            let thumb = key.as_ref().and_then(|k| a.grid_thumbnail(k));
                            // The name and artwork own file drags. Leave the unused
                            // part of a Details row available for rectangle selection.
                            let mut content = div()
                                .id(("wpd-drag", i))
                                .min_w_0()
                                .max_w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(grid, |d| d.flex_col().justify_center().size_full())
                                .child(super::portable_art::artwork(
                                    a,
                                    &view,
                                    o,
                                    grid,
                                    tile,
                                    thumb.as_ref(),
                                ))
                                .child(
                                    div()
                                        .min_w_0()
                                        .max_w_full()
                                        .truncate()
                                        .text_size(a.file_text(false))
                                        .child(o.name.clone()),
                                );
                            if !o.storage && b.idle() {
                                content = content.on_drag(
                                    PortableDrag(t, epoch.clone(), i, o.name.clone()),
                                    |drag, _, _, cx| cx.new(|_| drag.clone()),
                                );
                            }
                            let left = view.clone();
                            let tok = epoch.clone();
                            let release = tok.clone();
                            let clicked = view.clone();
                            content = content
                                .on_mouse_down(MouseButton::Left, move |ev, w, c| {
                                    c.stop_propagation();
                                    left.update(c, |a, c| {
                                        a.portable_press(t, &tok, Press::Item(i), ev, w, c);
                                    });
                                })
                                .on_click(move |ev, _, c| {
                                    if ev.modifiers().control || ev.modifiers().shift {
                                        return;
                                    }
                                    clicked.update(c, |a, c| {
                                        if let Some(b) = a.portable.tabs.get_mut(&t).filter(|b| {
                                            b.idle()
                                                && Arc::ptr_eq(&release, &b.epoch)
                                                && b.selection.selected.len() > 1
                                        }) {
                                            b.selection.select(i, &b.visible, false, false);
                                            a.notify_pane(t, c);
                                            c.notify();
                                        }
                                    });
                                });
                            let mut cell = h_flex()
                                .id(("wpd", i))
                                .size_full()
                                .min_w_0()
                                .gap_2()
                                .when(!grid, |d| d.px_2())
                                .rounded_md()
                                .when(selected, |d| d.bg(accent).text_color(ink))
                                .when(!selected, |d| d.hover(move |d| d.bg(hover)))
                                .child(if grid {
                                    content.into_any_element()
                                } else {
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(content)
                                        .into_any_element()
                                });
                            if thumb.is_none()
                                && key.is_some()
                                && b.idle()
                                && b.previews.pending.is_none()
                                && !b.previews.attempted.contains_key(&i)
                            {
                                let owner = view.clone();
                                let epoch = epoch.clone();
                                let viewport = viewport.clone();
                                cell = cell.on_prepaint_child(move |_, w, c| {
                                    if w.is_window_active() {
                                        owner.update(c, |a, c| {
                                            a.request_device_image(
                                                t,
                                                &epoch,
                                                pos,
                                                viewport.clone(),
                                                c,
                                            )
                                        });
                                    }
                                });
                            }
                            if details {
                                let size = if o.storage { o.capacity } else { o.size }
                                    .map(format_size)
                                    .unwrap_or_default();
                                let color = if selected { ink } else { muted };
                                cell = cell.child(
                                    div()
                                        .w(px(102. * zoom))
                                        .text_color(color)
                                        .truncate()
                                        .text_size(a.file_text(true))
                                        .child(size),
                                );
                                if width >= 460. * zoom {
                                    cell = cell.child(
                                        div()
                                            .w(px(167. * zoom))
                                            .text_color(color)
                                            .truncate()
                                            .text_size(a.file_text(true))
                                            .child(o.modified.map(format_date).unwrap_or_default()),
                                    );
                                }
                            }
                            if o.folder {
                                let mut child = path.clone();
                                child.folders.push(o.name.clone());
                                let entity = view.clone();
                                let token = epoch.clone();
                                cell = cell.on_prepaint_child(move |bounds, _, cx| {
                                    entity.update(cx, |a, _| {
                                        if a.portable.tabs.get(&t).is_some_and(|b| {
                                            b.idle() && Arc::ptr_eq(&token, &b.epoch)
                                        }) {
                                            a.register_drag_hover_target(DragHoverTarget {
                                                id: DragHoverId::Folder(
                                                    t,
                                                    PathBuf::from(child.label()),
                                                ),
                                                bounds,
                                                kind: DragHoverKind::Folder,
                                                command: DragHoverCommand::Process(
                                                    Action::NavigateLocation {
                                                        tab: t,
                                                        location: Location::Portable(child.clone()),
                                                    },
                                                ),
                                                drop_command: Some(
                                                    DragHoverDropCommand::PortableUpload(
                                                        child.clone(),
                                                    ),
                                                ),
                                            });
                                        }
                                    });
                                });
                            }
                            let left = view.clone();
                            let right = view.clone();
                            let tok = epoch.clone();
                            let other = tok.clone();
                            cell = cell
                                .on_mouse_down(MouseButton::Left, move |ev, w, c| {
                                    c.stop_propagation();
                                    left.update(c, |a, c| {
                                        a.portable_press(t, &tok, Press::Row(i), ev, w, c);
                                    });
                                })
                                .on_mouse_down(MouseButton::Right, move |_, _, c| {
                                    right.update(c, |a, c| {
                                        a.activate_tab(t);
                                        if let Some(b) =
                                            a.portable.tabs.get_mut(&t).filter(|b| {
                                                b.idle() && Arc::ptr_eq(&other, &b.epoch)
                                            })
                                        {
                                            if !b.selection.selected.contains(&i) {
                                                b.selection.select(i, &b.visible, false, false);
                                            }
                                        }
                                        a.notify_pane(t, c);
                                        c.notify();
                                    });
                                });
                            row = if grid {
                                row.child(
                                    div()
                                        .w(gpui::relative(1. / columns as f32))
                                        .h_full()
                                        .min_w_0()
                                        .p(px(inset))
                                        .child(cell),
                                )
                            } else {
                                row.child(cell)
                            };
                        }
                        row.into_any_element()
                    })
                    .collect()
            },
        )
        .track_scroll(&scroll)
        .flex_1()
        .min_h_0()
        .w_full();
        let area = div()
            .id(("portable-menu", t.0))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(list)
            .on_mouse_down(
                MouseButton::Left,
                c.listener(move |a, ev: &gpui::MouseDownEvent, w, c| {
                    c.stop_propagation();
                    a.portable_press(t, &background_epoch, Press::Background, ev, w, c);
                }),
            )
            .context_menu(move |m, w, c| {
                let a = menu.read(c);
                let Some(b) = a
                    .portable
                    .tabs
                    .get(&t)
                    .filter(|b| Arc::ptr_eq(&b.epoch, &menu_epoch))
                else {
                    return m;
                };
                let tools = a.portable_tools(t);
                let only = b.selection.selected.len() == 1 && b.idle();
                let file = only && b.selection.selected.iter().any(|&i| !b.rows[i].folder);
                let views = menu.clone();
                let mode = mode.clone();
                let mut m = m.submenu("View", w, c, move |mut m, _, _| {
                    for (label, value) in [
                        ("Details", ViewMode::Details),
                        ("List", ViewMode::List),
                        ("Icons", ViewMode::Grid),
                    ] {
                        let app = views.clone();
                        m = m.item(
                            PopupMenuItem::new(label)
                                .checked(value == mode || value == ViewMode::Details && details)
                                .on_click(move |_, _, c| {
                                    app.update(c, |a, c| {
                                        if a.portable_path(t).is_some() {
                                            a.activate_tab(t);
                                            a.set_pane_view_mode(t, value.clone());
                                            a.notify_pane(t, c);
                                            c.notify();
                                        }
                                    })
                                }),
                        );
                    }
                    m
                });
                m = m.separator();
                for (label, cmd, enabled) in [
                    ("Open", Open, only && !file),
                    ("Quick View", Preview, file),
                    ("Thumbnail", Thumbnail, file),
                    ("Copy", Copy, tools.copy),
                    ("Paste", Paste, tools.paste),
                    ("New folder", Create, tools.write),
                    ("Rename", Rename, tools.rename),
                    ("Delete permanently…", Delete, tools.delete),
                    ("Copy to folder…", Save, tools.copy),
                    ("Copy files here…", Upload, tools.write),
                    ("Copy folder here…", Folder, tools.write),
                    ("Refresh", Refresh, true),
                ] {
                    let owner = menu.clone();
                    let guard = menu_epoch.clone();
                    m = m.item(PopupMenuItem::new(label).disabled(!enabled).on_click(
                        move |_, w, c| {
                            owner.update(c, |a, c| {
                                if a.portable
                                    .tabs
                                    .get(&t)
                                    .is_some_and(|b| Arc::ptr_eq(&b.epoch, &guard))
                                {
                                    a.activate_tab(t);
                                    a.portable_command(t, cmd, w, c);
                                }
                            });
                        },
                    ));
                }
                m
            })
            .open_on_release();
        let reserve = crate::ui::status_layout::clearance(width, w, self.state.focused_tile == t);
        body.child(area)
            .when(!status.is_empty(), |d| {
                d.child(
                    h_flex()
                        .flex_none()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(muted)
                        .child(div().flex_1().min_w_0().truncate().child(status))
                        .when(busy, |d| d.child(button(stop_label, Stop)))
                        .when(reconnect, |d| d.child(button("Refresh", Refresh))),
                )
            })
            .child(div().flex_none().h(reserve))
            .children(confirmation)
            .into_any_element()
    }
}

fn thumbnail(bytes: Vec<u8>) -> Option<Arc<RenderImage>> {
    use image::ImageDecoder;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(64 * 1024 * 1024);
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > 16_000_000
        || decoder.total_bytes() > 64 * 1024 * 1024
    {
        return None;
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut preview = image::DynamicImage::from_decoder(decoder)
        .ok()?
        .thumbnail(256, 256);
    preview.apply_orientation(orientation);
    let mut rgba = preview.to_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn portable_delete_requires_the_same_visible_selection_and_listing() {
        let epoch = Arc::new(());
        let mut selection = SelectionState::default();
        let visible = [4, 1, 6, 2];
        assert!(DeleteSelection::capture(&epoch, &visible, &selection).is_none());
        selection.select(1, &visible, false, false);
        selection.select(2, &visible, false, true);
        let ctrl = DeleteSelection::capture(&epoch, &visible, &selection).unwrap();
        assert_eq!(ctrl.indices, [1, 2]);
        assert!(ctrl.current(&epoch, &selection));
        assert!(!ctrl.current(&Arc::new(()), &selection));
        assert!(DeleteSelection::capture(&epoch, &[1, 4], &selection).is_none());
        selection.select(4, &visible, false, false);
        selection.select(1, &visible, true, false);
        let shift = DeleteSelection::capture(&epoch, &visible, &selection).unwrap();
        assert_eq!(shift.indices, [4, 1]);
        assert!(!ctrl.current(&epoch, &selection));
        selection.toggle_all_visible(&visible);
        let all = DeleteSelection::capture(&epoch, &visible, &selection).unwrap();
        assert_eq!(all.indices, visible);
        assert!(!shift.current(&epoch, &selection));
        selection.clear();
        assert!(!all.current(&epoch, &selection));
    }

    #[test]
    fn portable_grid_limits_requests_to_the_viewport_and_listing() {
        let mut a = GridPreviews::default();
        let b = GridPreviews::default();
        assert_ne!(a.key(7), b.key(7));
        assert_ne!(a.key(7), a.key(8));
        assert!(!a.begin(7, 1, 2..10));
        assert!(a.begin(7, 2, 2..10));
        assert!(!a.begin(7, 2, 2..10));
        a.pending = Some(Operation::new(&Default::default(), false));
        assert!(!a.begin(8, 3, 2..10));
        a.cancel();
        assert!(a.pending.take().unwrap().stop.load(Ordering::Acquire));
        assert!(a.begin(12, 11, 10..18));
        assert!(a.begin(7, 2, 2..10));
    }

    #[test]
    fn portable_thumbnails_decode_in_memory_and_bound_output() {
        let source = image::RgbaImage::new(640, 320);
        let mut data = std::io::Cursor::new(vec![]);
        source.write_to(&mut data, image::ImageFormat::Png).unwrap();
        let decoded = thumbnail(data.into_inner()).unwrap();
        assert_eq!(u32::from(decoded.size(0).width), 256);
        assert_eq!(u32::from(decoded.size(0).height), 128);
        assert!(thumbnail(b"not an image".to_vec()).is_none());
        let source = image::RgbaImage::new(8193, 1);
        let mut data = std::io::Cursor::new(vec![]);
        source.write_to(&mut data, image::ImageFormat::Png).unwrap();
        assert!(thumbnail(data.into_inner()).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn portable_stalled_delete_detaches_and_rejects_late_completion() {
        let retired = Arc::new(SessionSignal::default());
        let op = Operation::new(&retired, true);
        let (tx, rx) = flume::bounded(2);
        let Event::Finish(Err(message)) = op.receive(&rx, tokio::time::sleep).await else {
            panic!("stalled operation must end")
        };
        assert!(message.contains("timed out"));
        assert!(retired.closed.load(Ordering::Acquire) && op.stop.load(Ordering::Acquire));
        drop(rx);
        assert!(tx
            .try_send(Event::Finish(Ok((vec![], Reply::Listing(vec![])))))
            .is_err());
        let (tx, _) = flume::bounded(1);
        let fresh = Operation::new(&Default::default(), true);
        assert!(!Arc::ptr_eq(&op, &fresh));
        assert!(!fresh.retired.closed.load(Ordering::Acquire));
        let (old_tx, _old_rx) = flume::bounded(1);
        let queue = Queue {
            tx: old_tx,
            retired,
        };
        assert!(!queue.submit(Job {
            trail: vec![],
            descend: vec![],
            request: Request::List,
            cancel: op,
            reply: tx
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn portable_retiring_a_preview_session_releases_queued_delete() {
        let session = Arc::new(SessionSignal::default());
        let preview = Operation::new(&session, false);
        let delete = Operation::new(&session, true);
        let (_ptx, prx) = flume::bounded(2);
        let (_dtx, drx) = flume::bounded(2);
        let start = tokio::time::Instant::now();
        preview.cancel();
        let (_, outcome) = tokio::join!(
            preview.receive(&prx, tokio::time::sleep),
            delete.receive(&drx, tokio::time::sleep)
        );
        assert!(matches!(outcome,Event::Finish(Err(e)) if e.contains("session stopped")));
        assert!(delete.stop.load(Ordering::Acquire));
        assert!(!delete.delete.as_ref().unwrap().submitted());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn portable_cancel_wakes_even_without_a_worker_reply() {
        let op = Operation::new(&Default::default(), true);
        let (_tx, rx) = flume::bounded(2);
        let start = tokio::time::Instant::now();
        let stop = op.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop.cancel()
        });
        assert!(
            matches!(op.receive(&rx,tokio::time::sleep).await,Event::Finish(Err(e)) if e.contains("Cancelled"))
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn portable_progress_extends_deadline_and_closure_ends_a_wait() {
        let op = Operation::new(&Default::default(), true);
        let (tx, rx) = flume::bounded(2);
        tokio::spawn(async move {
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_secs(12)).await;
                tx.send(Event::Progress(0, 0)).unwrap();
            }
            tx.send(Event::Finish(Ok((vec![], Reply::Listing(vec![])))))
                .unwrap();
        });
        for _ in 0..3 {
            assert!(matches!(
                op.receive(&rx, tokio::time::sleep).await,
                Event::Progress(..)
            ));
        }
        assert!(matches!(
            op.receive(&rx, tokio::time::sleep).await,
            Event::Finish(Ok(_))
        ));
        assert!(!op.retired.closed.load(Ordering::Acquire));
        assert!(
            matches!(op.receive(&rx,tokio::time::sleep).await,Event::Finish(Err(e)) if e.contains("ended"))
        );
    }
}
