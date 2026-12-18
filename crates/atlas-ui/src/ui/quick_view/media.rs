//! The viewer owns channels and snapshots only. Native calls, including
//! destruction and GPU readback, run on the same dedicated MTA thread.
use super::*;
use atlas_model::settings::QuickViewMedia;
use atlas_win_space::quick_view::{Event, Player, Transport, in_media_apartment};
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::time::Duration;

// A stuck third-party decoder must not occupy the preview worker pool or
// allow repeated navigation to create an unbounded number of threads.
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
const TIMEOUT: Duration = Duration::from_secs(10);
const OPENED: u8 = 1;
const FAILED: u8 = 2;
const CHANGED: u8 = 4;
const FRAME: u8 = 8;
const ENDED: u8 = 16;

enum Command {
    Wake,
    Key(String),
    Seek(f32),
    Volume { level: f32, save: bool },
    Active(bool),
}

struct Snapshot {
    state: Transport,
    image: Option<Arc<RenderImage>>,
    persist: bool,
    expecting_video: bool,
}

pub(super) struct Controller {
    pub(super) state: Option<Transport>,
    pub(super) sliders: footer::Sliders,
    commands: flume::Sender<Command>,
    cancelled: Arc<AtomicBool>,
    _receiver: Task<()>,
}

impl Controller {
    pub(super) fn activate(&self, active: bool) {
        let _ = self.commands.try_send(Command::Active(active));
    }

    pub(super) fn key(&self, key: &str) {
        if self.state.is_some() {
            let _ = self.commands.try_send(Command::Key(key.to_owned()));
        }
    }

    pub(super) fn volume(&self, level: f32, save: bool) {
        let _ = self.commands.try_send(Command::Volume { level, save });
    }

    pub(super) fn seek(&self, fraction: f32) {
        let _ = self.commands.try_send(Command::Seek(fraction));
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.commands.try_send(Command::Wake);
        // No join. Dropping the receiver also wakes a blocked frame producer.
    }
}

struct Worker {
    path: PathBuf,
    version: Option<Version>,
    video: bool,
    prefs: QuickViewMedia,
    active: bool,
    cancelled: Arc<AtomicBool>,
    commands: flume::Receiver<Command>,
    updates: flume::Sender<Snapshot>,
}

impl Worker {
    fn run(mut self, signal: flume::Sender<Command>) -> Option<()> {
        if self.cancelled.load(Ordering::Acquire) { return None; }
        let trace = std::env::var_os("FLDR_QUICK_VIEW_TIMING").is_some();
        let source = quick::version(&self.path).ok()?;
        if !source.file || self.version.as_ref().is_some_and(|expected| expected != &source) {
            if trace { eprintln!("Quick View media: source version unavailable or changed"); }
            return None;
        }
        macro_rules! native {
            ($stage:literal, $result:expr) => {
                $result.inspect_err(|e| {
                    if trace { eprintln!("Quick View media {}: {e:?}", $stage); }
                }).ok()?
            }
        }

        // Callbacks must never wait for a render, a COM call or another callback.
        // Coalesce wakeups while preserving failure/open events even under load.
        let flags = Arc::new(AtomicU8::new(0));
        let events = flags.clone();

        let start = Instant::now();
        if trace { eprintln!("Quick View media opening"); }
        let mut player = native!("open", Player::open(&source.path, self.video,
            self.prefs.volume, self.prefs.muted, move |event| {
                let bit = match event {
                    Event::Opened => OPENED, Event::Failed(code) => {
                        if trace { eprintln!("Quick View MediaFailed HRESULT {code:#010x}"); }
                        FAILED
                    },
                    Event::Changed => CHANGED, Event::Frame => FRAME, Event::Ended => ENDED,
                };
                if events.fetch_or(bit, Ordering::AcqRel) == 0 {
                    let _ = signal.try_send(Command::Wake);
                }
            }));
        // Disconnect the UI before any potentially slow native teardown.
        let updates = self.updates;
        if trace { eprintln!("Quick View source assigned {:?}", start.elapsed()); }
        let mut first_frame = true;
        let mut frame_errors = 0u8;
        let mut opened = false;
        let mut wants_play = self.prefs.autoplay;
        let mut state = Transport::default();
        while !self.cancelled.load(Ordering::Acquire) {
            let command = self.commands.recv().ok()?;
            if self.cancelled.load(Ordering::Acquire) { break; }
            let bits = flags.swap(0, Ordering::AcqRel);
            if bits & FAILED != 0 { return None; }
            let first = !opened && bits & OPENED != 0;
            opened |= first;
            if first && trace { eprintln!("Quick View MediaOpened {:?}", start.elapsed()); }
            let mut persist = false;
            if bits & ENDED != 0 { wants_play = false; }
            let mut refresh = first || bits & (CHANGED | ENDED) != 0;
            let mut apply_play = first && wants_play;
            match command {
                Command::Active(active) => {
                    self.active = active;
                    apply_play = wants_play;
                }
                Command::Key(key) if opened => {
                    if key == "k" {
                        wants_play = !wants_play;
                        apply_play = true;
                    } else {
                        native!("command", player.command(&key));
                        persist = matches!(key.as_str(), "+" | "-" | "m");
                    }
                    refresh = true;
                }
                Command::Volume { level, save } if opened => {
                    native!("volume", player.set_volume(level));
                    persist = save;
                    refresh = true;
                }
                Command::Seek(fraction) if opened => {
                    native!("seek", player.seek(fraction));
                    refresh = true;
                }
                _ => {}
            }
            if !opened { continue; }
            // Consume a pending opening sample before Play can advance the clock.
            let image = if self.video && (first || bits & FRAME != 0) {
                if first_frame && trace && bits & FRAME != 0 {
                    eprintln!("Quick View first video signal {:?}", start.elapsed());
                }
                // A frame signal can outlive its sample across Play, seek and EOS.
                // Discard the stale signal and wait for the next native callback.
                let frame = match player.take_frame() {
                    Ok(frame) => {
                        if frame.is_some() { frame_errors = 0; }
                        frame
                    }
                    Err(error) => {
                        frame_errors = frame_errors.saturating_add(1);
                        if trace { eprintln!("Quick View video frame {frame_errors}: {error:?}"); }
                        if frame_errors >= 8 && bits & ENDED == 0 { return None; }
                        None
                    }
                };
                if let Some(frame) = frame {
                    if first_frame && trace {
                        eprintln!("Quick View first frame copied {:?}", start.elapsed());
                    }
                    first_frame = false;
                    let pixels = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)?;
                    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
                } else { None }
            } else { None };
            // MediaPlayer opens paused. Request the initial sample without
            // advancing the clock when autoplay is disabled.
            if first && self.video && !wants_play && image.is_none() {
                native!("initial seek", player.seek(0.));
            }
            if apply_play {
                // Arm the UI deadline *before* entering Play, even when the
                // user starts a previously paused video after a long delay.
                if self.video && self.active && wants_play {
                    updates.send(Snapshot {
                        state, image: None, persist: false, expecting_video: true,
                    }).ok()?;
                }
                if self.cancelled.load(Ordering::Acquire) { break; }
                native!("play/pause", player.set_playing(self.active && wants_play));
                refresh = true;
            }
            if refresh { state = player.state(); }
            if !refresh && image.is_none() { continue; }
            if self.cancelled.load(Ordering::Acquire) { break; }
            updates.send(Snapshot {
                state, image, persist, expecting_video: self.video && (first_frame || (self.active && wants_play)),
            }).ok()?;
        }
        Some(())
    }
}

impl Viewer {
    pub(super) fn open_media(&mut self, version: Option<Version>, video: bool, serial: u64,
        w: &Window, cx: &mut Context<Self>) {
        let Ok(slot) = SLOTS.try_acquire() else { self.media_error = true; return; };
        let (commands, inbox) = flume::bounded(32);
        let (updates, rx) = flume::bounded(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            path: self.path(), version, video, prefs: self.prefs, active: self.awake,
            cancelled: cancelled.clone(), commands: inbox, updates,
        };
        let signal = commands.clone();
        if std::thread::Builder::new().name("quick-view-media".into()).spawn(move || {
            let _slot = slot;
            if let Err(error) = in_media_apartment(move || { worker.run(signal); }) {
                if std::env::var_os("FLDR_QUICK_VIEW_TIMING").is_some() {
                    eprintln!("Quick View media apartment: {error:?}");
                }
            }
        }).is_err() {
            self.media_error = true;
            return;
        }

        let receiver = cx.spawn_in(w, async move |weak, cx| {
            // Source open and frame delivery have independent deadlines. Position
            // notifications alone must never keep a failed video alive.
            let mut deadline = Some(Instant::now() + TIMEOUT);
            let mut expecting = false;
            loop {
                let receive = async { rx.recv_async().await.ok() };
                let next = if let Some(end) = deadline {
                    smol::future::or(receive, async { smol::Timer::at(end).await; None }).await
                } else { receive.await };
                let Some(update) = next else { break; };
                if deadline.is_some_and(|end| Instant::now() >= end) { break; }
                if !update.expecting_video {
                    deadline = None;
                } else if !expecting || update.image.is_some() {
                    deadline = Some(Instant::now() + TIMEOUT);
                }
                expecting = update.expecting_video;
                let accepted = weak.update_in(cx, |this, w, cx| {
                    if this.generation.load(Ordering::Acquire) != serial { return false; }
                    let Some(controller) = &mut this.player else { return false; };
                    controller.sliders.sync(update.state, w, cx);
                    controller.state = Some(update.state);
                    if let Some(image) = update.image {
                        if let Some(old) = this.current.replace(image) { let _ = w.drop_image(old); }
                    }
                    if update.persist {
                        this.prefs.muted = update.state.muted;
                        this.prefs.volume = update.state.volume;
                        this.save_preferences(cx);
                    }
                    cx.notify();
                    true
                }).unwrap_or(false);
                if !accepted { return; }
                // Even a continuously ready channel must yield to input and painting.
                smol::future::yield_now().await;
            }
            if std::env::var_os("FLDR_QUICK_VIEW_TIMING").is_some() {
                eprintln!("Quick View media fallback: {}", if rx.is_disconnected() {
                    "worker exited"
                } else { "native operation timed out" });
            }
            let _ = weak.update_in(cx, |this,w,cx| {
                if this.generation.load(Ordering::Acquire) != serial { return; }
                this.player = None;
                this.media_error = true;
                if let Some(old) = this.current.take() { let _ = w.drop_image(old); }
                if video { this.request(this.requested, w, cx); }
                cx.notify();
            });
        });
        let sliders = footer::Sliders::new(cx);
        self.player = Some(Controller { state: None, sliders, commands, cancelled, _receiver: receiver });
    }
}

#[cfg(test)]
#[::core::prelude::v1::test]
#[ignore = "Set FLDR_VIDEO_SAMPLES to local Windows test files"]
fn quick_view_video_worker() {
    for (i,path) in std::env::split_paths(&std::env::var_os("FLDR_VIDEO_SAMPLES").unwrap()).enumerate(){
        let version=quick::version(&path).unwrap();
        let (commands,inbox)=flume::bounded(32);
        let (updates,rx)=flume::bounded(1);
        let cancelled=Arc::new(AtomicBool::new(false));
        let prefs=QuickViewMedia{muted:true,autoplay:true,..Default::default()};
        let worker=Worker{path,version:Some(version),video:true,prefs,active:true,cancelled:cancelled.clone(),commands:inbox,updates};
        let signal=commands.clone();
        let thread=std::thread::spawn(move||in_media_apartment(move||{worker.run(signal);}).unwrap());
        let start=Instant::now();
        let mut frames=0;
        let mut ended=false;
        while start.elapsed()<TIMEOUT{
            let update=rx.recv_timeout(Duration::from_secs(4)).expect("worker snapshot");
            frames+=usize::from(update.image.is_some());
            if frames>0 && !update.expecting_video && update.state.progress.unwrap_or_default()>0.9 {ended=true;break;}
            if update.state.duration>5 && frames>=15{break;}
            std::thread::sleep(Duration::from_millis(12));
        }
        cancelled.store(true,Ordering::Release);
        drop(rx);
        let _=commands.try_send(Command::Wake);
        thread.join().unwrap();
        eprintln!("worker sample {i}: frames={frames}, ended={ended}");
        assert!(frames>0);
    }
}
