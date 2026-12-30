//! Quick View leases one device read from the pane's WPD apartment. The
//! visible order may outlive a render, but never a new listing or session.
use super::*;

pub(crate) struct DevicePreview {
    pub(crate) name: String,
    pub(crate) image: bool,
    epoch: Arc<()>,
    op: Arc<Operation>,
    events: Option<flume::Receiver<Event>>,
    pub(crate) file: Option<(Arc<portable::PreviewDir>, PathBuf)>,
}

type PreviewResult = Result<(portable::PreviewDir, PathBuf), String>;

impl DevicePreview {
    pub(crate) fn read(
        &mut self,
        rt: &tokio::runtime::Handle,
    ) -> Option<tokio::task::JoinHandle<PreviewResult>> {
        let rx = self.events.take()?;
        let op = self.op.clone();
        // The monitor lives independently of the GPUI window. If a driver
        // ignores cancellation, Operation still retires its blocked session.
        Some(rt.spawn(async move {
            loop {
                match op.receive(&rx, tokio::time::sleep).await {
                    Event::Progress(..) => continue,
                    Event::Finish(Ok((_, Reply::Preview(dir, path)))) => {
                        if op.stop.load(Ordering::Acquire) {
                            return Err("Preview cancelled".into());
                        }
                        return Ok((dir, path));
                    }
                    Event::Finish(Err(e)) => return Err(e),
                    _ => return Err("Unexpected device response".into()),
                }
            }
        }))
    }
}

impl Drop for DevicePreview {
    fn drop(&mut self) {
        self.op.cancel();
    }
}

fn is_photo(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if ext.len() > 8 {
        return false;
    }
    let ext = ext.to_ascii_lowercase();
    fldr_model::preview_cache::is_image_ext(&ext)
        || matches!(
            ext.as_str(),
            "heic"
                | "heif"
                | "apng"
                | "dng"
                | "cr2"
                | "cr3"
                | "nef"
                | "nrw"
                | "arw"
                | "raf"
                | "orf"
                | "rw2"
                | "pef"
                | "srw"
                | "rwl"
                | "3fr"
                | "psd"
                | "psb"
        )
}

fn photo_order(
    visible: &[usize],
    selected: usize,
    mut eligible: impl FnMut(usize) -> bool,
) -> Option<(Vec<usize>, usize)> {
    let mut order = Vec::new();
    let mut position = None;
    for (pos, &row) in visible.iter().enumerate() {
        if row == selected {
            position = Some(order.len());
        }
        // Include the requested image even if its size is unknown so its
        // specific error can be shown. Skip known bad neighbors when stepping.
        if row == selected || eligible(row) {
            order.push(pos);
        }
    }
    Some((order, position?))
}

impl Browser {
    pub(super) fn cancel_viewer(&mut self) {
        if let Some(op) = self.viewer.upgrade() {
            op.cancel();
        }
    }

    fn preview_at(&mut self, pos: usize) -> Result<DevicePreview, String> {
        let unavailable = "The device folder changed. Close Quick View and refresh.";
        let index = *self.visible.get(pos).ok_or(unavailable)?;
        let object = self
            .rows
            .get(index)
            .filter(|o| !o.storage && !o.folder)
            .ok_or(unavailable)?
            .clone();
        let parent = self.trail.last().cloned().ok_or(unavailable)?;
        if !self.idle() {
            return Err("Device busy or disconnected. Unlock the phone and refresh.".into());
        }
        self.previews.cancel();
        self.cancel_viewer();
        let op = Operation::new(&self.jobs.retired, false);
        let (reply, events) = flume::bounded(2);
        let name = object.name.clone();
        if !self.jobs.submit_preview(Job {
            trail: vec![parent],
            descend: vec![],
            request: Request::Preview(object),
            cancel: op.clone(),
            reply,
        }) {
            return Err(
                "Device preview queue unavailable. Refresh the folder and try again.".into(),
            );
        }
        self.viewer = Arc::downgrade(&op);
        Ok(DevicePreview {
            image: is_photo(&name),
            name,
            epoch: self.epoch.clone(),
            op,
            events: Some(events),
            file: None,
        })
    }
}

impl App {
    /// GPUI may resolve Space to ToggleQuickView before the raw key listener.
    pub(crate) fn toggle_device_preview(
        &mut self,
        tile: TabId,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.portable_path(tile).is_none() {
            return false;
        }
        self.portable_command(tile, Command::Preview, w, cx);
        true
    }

    pub(super) fn open_selected_device_preview(
        &mut self,
        tile: TabId,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = self.portable.tabs.get_mut(&tile) else {
            return;
        };
        let selection = &b.selection;
        let Some(index) = selection
            .keyboard_cursor
            .filter(|i| selection.selected.contains(i))
            .or_else(|| {
                b.visible
                    .iter()
                    .find(|i| selection.selected.contains(*i))
                    .copied()
            })
        else {
            return;
        };
        let Some(o) = b.rows.get(index).filter(|o| !o.folder && !o.storage) else {
            return;
        };
        let image = is_photo(&o.name);
        let Some((order, pos)) = photo_order(&b.visible, index, |i| {
            image
                && b.rows.get(i).is_some_and(|o| {
                    !o.folder
                        && !o.storage
                        && o.size
                            .is_some_and(|s| (1..=portable::QUICK_VIEW_LIMIT).contains(&s))
                        && is_photo(&o.name)
                })
        }) else {
            return;
        };
        match b.preview_at(order[pos]) {
            Ok(read) => self.preview_portable_file(tile, order, pos, read, w, cx),
            Err(message) => {
                self.toast_error(message);
                cx.notify();
            }
        }
    }

    pub(crate) fn device_preview_current(&self, tile: TabId, item: &DevicePreview) -> bool {
        self.portable.tabs.get(&tile).is_some_and(|b| {
            self.portable_path(tile) == Some(&b.path)
                && Arc::ptr_eq(&b.epoch, &item.epoch)
                && !b.jobs.retired()
                && !item.op.stop.load(Ordering::Acquire)
        })
    }

    pub(crate) fn step_device_preview(
        &mut self,
        tile: TabId,
        current: &DevicePreview,
        pos: usize,
        cx: &mut Context<Self>,
    ) -> Result<DevicePreview, String> {
        if !self.device_preview_current(tile, current) {
            return Err("The device folder changed. Close Quick View and refresh.".into());
        }
        if self.portable.transfer.is_some() {
            return Err("Wait for the device copy to finish.".into());
        }
        let browser = self
            .portable
            .tabs
            .get_mut(&tile)
            .ok_or("Device unavailable")?;
        let read = browser.preview_at(pos)?;
        browser
            .selection
            .navigate(browser.visible[pos], &browser.visible, false, false, None);
        let row = pos / browser.columns.max(1);
        self.scroll_handle_for(tile)
            .scroll_to_item(row, gpui::ScrollStrategy::Nearest);
        self.notify_pane(tile, cx);
        cx.notify();
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_quick_view_uses_filtered_order_and_skips_non_images() {
        let labels = ["one.HEIC", "unused.jpg", "notes.txt", "三.PNG", "last.JPEG"];
        let visible = [4, 2, 0, 3];
        let photo = |i: usize| is_photo(labels[i]);
        assert_eq!(photo_order(&visible, 0, photo), Some((vec![0, 2, 3], 1)));
        assert_eq!(photo_order(&visible, 1, photo), None);
        assert_eq!(photo_order(&visible, 2, |_| false), Some((vec![1], 0)));
        assert!(!is_photo("movie.mp4"));
        assert!(!is_photo("a.jpg.exe"));
    }

    fn simulated_read() -> (DevicePreview, flume::Sender<Event>) {
        let (tx, events) = flume::bounded(2);
        let session = Arc::new(SessionSignal::default());
        let preview = DevicePreview {
            name: "photo.jpg".into(),
            image: true,
            epoch: Arc::new(()),
            op: Operation::new(&session, false),
            events: Some(events),
            file: None,
        };
        (preview, tx)
    }

    #[tokio::test]
    async fn portable_quick_view_decodes_staged_png_and_jpeg() {
        use fldr_core::fs::preview::quick;
        for suffix in ["png", "jpg"] {
            let (mut preview, tx) = simulated_read();
            let task = preview.read(&tokio::runtime::Handle::current()).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("preview.{suffix}"));
            image::RgbImage::new(32, 20).save(&path).unwrap();
            assert!(tx.send(Event::Progress(0, 12)).is_ok());
            assert!(tx
                .send(Event::Finish(Ok((
                    vec![],
                    Reply::Preview(dir, path.clone())
                ))))
                .is_ok());
            let (dir, staged) = task.await.unwrap().unwrap();
            preview.file = Some((Arc::new(dir), staged));
            let (lease, input) = preview.file.as_ref().unwrap().clone();
            drop(preview);
            let version = quick::version(&input).unwrap();
            let content = quick::load(&version, 512, 0, || false).unwrap();
            assert_eq!(content.picture.unwrap().original, (32, 20));
            drop(lease);
            assert!(!path.exists());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn portable_quick_view_ends_on_disconnect_or_stalled_driver() {
        let (mut preview, tx) = simulated_read();
        let task = preview.read(&tokio::runtime::Handle::current()).unwrap();
        drop(tx);
        assert!(task.await.unwrap().is_err());
        let (mut preview, _blocked) = simulated_read();
        assert!(preview.op.claim());
        let task = preview.read(&tokio::runtime::Handle::current()).unwrap();
        assert!(task.await.unwrap().is_err());
        assert!(preview.op.retired.closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn portable_quick_view_cancels_and_discards_late_copies() {
        let (mut preview, tx) = simulated_read();
        let op = preview.op.clone();
        let task = preview.read(&tokio::runtime::Handle::current()).unwrap();
        assert!(preview.read(&tokio::runtime::Handle::current()).is_none());
        drop(preview);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.jpg");
        std::fs::write(&path, b"late payload").unwrap();
        assert!(tx
            .send(Event::Finish(Ok((
                vec![],
                Reply::Preview(dir, path.clone())
            ))))
            .is_ok());
        assert!(task.await.unwrap().is_err());
        assert!(op.stop.load(Ordering::Acquire));
        assert!(!path.exists());
    }
}
