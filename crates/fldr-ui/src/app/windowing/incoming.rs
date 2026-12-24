//! Explicit filesystem requests only. No shell execution or command forwarding.
use super::{registered, shell_selection};
use fldr_win_space::integration::{folder_pipe_name, verify_folder_peer};
use gpui::App as GpuiApp;
use std::{
    ffi::OsString,
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    runtime::Handle,
    time::timeout,
};

const LIMIT: usize = 32767;
const WAIT: Duration = Duration::from_secs(2);

pub(crate) struct Request {
    pub folder: PathBuf,
    pub selection: Option<PathBuf>,
    awaiting_selection: bool,
}

impl Request {
    pub fn parse(args: &[PathBuf]) -> Option<Self> {
        // Windows removes the quotes in /select,"C:\some file". Split only
        // the switch prefix, never commas or whitespace inside the filename.
        let path = match args {
            [flag, path] if flag == Path::new("--open-folder") => {
                return Self::new(std::path::absolute(path).ok()?, false);
            }
            [flag, path] if flag == Path::new("--select")
                || flag.as_os_str().eq_ignore_ascii_case("/select")
                || flag.as_os_str().eq_ignore_ascii_case("/select,") => path.clone(),
            [arg] => {
                let raw = arg.as_os_str();
                let prefix = b"/select,";
                if !raw.as_encoded_bytes().get(..prefix.len())?.eq_ignore_ascii_case(prefix) {
                    return None;
                }
                // The prefix is ASCII. Preserve the original UTF-16 suffix.
                OsString::from_wide(&raw.encode_wide().skip(prefix.len()).collect::<Vec<_>>()).into()
            }
            _ => return None,
        };
        if path.as_os_str().is_empty() { return None; }
        Self::new(std::path::absolute(path).ok()?, true)
    }

    fn new(path: PathBuf, select: bool) -> Option<Self> {
        if !path.is_absolute() || path.as_os_str().encode_wide().any(|c| c == 0) {
            return None;
        }
        let path = fldr_core::fs::paths::normalize_wsl_unc_path(path);
        let folder = if select {
            path.parent()?.to_owned()
        } else {
            path.clone()
        };
        if fldr_core::vault::live::is_private(&folder) {
            return None;
        }
        Some(Self {
            folder,
            selection: select.then_some(path),
            awaiting_selection: false,
        })
    }

    /// Only the registered folder verb has a possible second, item-bearing
    /// Shell call. A direct --select request already has everything it needs.
    pub(crate) fn launch(mut self, runtime: &Handle) -> Option<(Self, Option<Followup>)> {
        let follow = if self.selection.is_none() {
            shell_selection::start(&self.folder).map(|pending| Followup {
                folder: self.folder.clone(),
                pending,
            })
        } else {
            None
        };
        // The checked peer can reuse an eligible tab immediately, even if
        // the filename arrives later. No startup delay for folder-only opens.
        self.awaiting_selection = follow.is_some();
        if !self.forward(runtime) { return Some((self, follow)); }
        // This forwarding process owns the STA. Keep it alive off the main
        // application's UI thread for late SelectItem calls and revocation.
        if let Some(next) = follow {
            next.drain(|request| { request.forward(runtime); });
        }
        None
    }

    fn forward(&self, runtime: &Handle) -> bool {
        let Ok(name) = folder_pipe_name() else { return false };
        runtime.block_on(async { matches!(timeout(WAIT, self.send(&name)).await, Ok(Ok(1))) })
    }

    async fn send(&self, name: &str) -> io::Result<u8> {
        // During a burst another client can take the listening instance
        // just before the server replaces it. Retry only *opening* a busy pipe
        // within the existing WAIT deadline. Never replay a sent request.
        let mut client = loop {
            match ClientOptions::new().open(name) {
                Err(error)
                    if error.raw_os_error()
                        == Some(windows::Win32::Foundation::ERROR_PIPE_BUSY.0 as i32) =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => break result?,
            }
        };
        if !verify_folder_peer(&client, true) {
            return Ok(0);
        }
        let path = self.selection.as_ref().unwrap_or(&self.folder);
        let bytes: Vec<_> = path
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect();
        if bytes.len() > LIMIT * 2 {
            return Ok(0);
        }
        // 0 and 1 retain their original folder and exact-file meanings.
        // 2 is a folder whose temporary Shell view may still hear an item.
        let kind = if self.awaiting_selection { 2 } else { self.selection.is_some() as u8 };
        client.write_u8(kind).await?;
        client.write_u16_le(bytes.len() as u16).await?;
        client.write_all(&bytes).await?;
        client.read_u8().await
    }

    async fn read(server: &mut NamedPipeServer) -> io::Result<Option<Self>> {
        if !verify_folder_peer(server, false) {
            return Ok(None);
        }
        let select = server.read_u8().await?;
        let size = server.read_u16_le().await? as usize;
        if select > 2 || size == 0 || size % 2 != 0 {
            return Ok(None);
        }
        let mut bytes = vec![0; size];
        server.read_exact(&mut bytes).await?;
        let words: Vec<_> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(Self::new(OsString::from_wide(&words).into(), select == 1).map(|mut request| {
            request.awaiting_selection = select == 2;
            request
        }))
    }

    fn dispatch(self, cx: &mut GpuiApp) -> bool {
        let windows = registered(cx);
        let active = cx.active_window();
        let Some(preferred) = windows
            .iter()
            .find(|w| Some(w.handle) == active)
            .or_else(|| windows.first())
        else {
            return false;
        };
        let reveal = self.selection.is_some() || self.awaiting_selection;
        let target = if reveal {
            let Some(source) = preferred.view.upgrade() else {
                return false;
            };
            let primary = source.read(cx);
            // A browser is often foreground, leaving GPUI with no active
            // window. Rank eligible windows from the same profile only.
            let best = windows
                .iter()
                .filter_map(|candidate| {
                    let view = candidate.view.upgrade()?;
                    let app = view.read(cx);
                    if app.state.profiles.active().id != primary.state.profiles.active().id
                        || app.waiting_for_moved_tab
                        || app.close_after_tab_transfer
                        || !matches!(
                            app.active_claim(),
                            None | Some(crate::ui::overlay_focus::OverlayClaim::SearchFilter)
                        )
                    {
                        return None;
                    }
                    let rank = (
                        app.reveal_tab(&self.folder).is_none(),
                        candidate.handle != preferred.handle,
                    );
                    Some((rank, candidate))
                })
                .min_by_key(|(rank, _)| *rank);
            let Some((_, target)) = best else {
                // Never change the selection under a confirmation or edit.
                // Use an independent window in this process, preserving the
                // modal's focus and avoiding a second session writer.
                if primary.vault.is_some()
                    || primary.waiting_for_moved_tab
                    || primary.close_after_tab_transfer
                {
                    return false;
                }
                let settings = primary.state.settings.clone();
                let seed = primary.window_seed();
                let rt = primary.rt.clone();
                let Ok(new) = super::open_window(rt, settings, seed, vec![self.folder], true, cx)
                else {
                    return false;
                };
                return new
                    .view
                    .update(cx, |app, cx| {
                        if let Some(path) = self.selection {
                            app.request_reveal(app.state.focused_tile, path);
                        }
                        cx.notify();
                    })
                    .is_ok();
            };
            target
        } else {
            preferred
        };
        let Some(view) = target.view.upgrade() else {
            return false;
        };
        target
            .handle
            .update(cx, |_, window, cx| {
                view.update(cx, |app, cx| {
                    if app.vault.is_some()
                        || app.waiting_for_moved_tab
                        || app.close_after_tab_transfer
                    {
                        return false;
                    }
                    let current = app.state.focused_tile;
                    let same = app
                        .tab_data_for(current)
                        .and_then(|tab| tab.location.fs_dir())
                        == Some(&self.folder);
                    if reveal {
                        if !app.open_reveal(self.folder, self.selection, cx) {
                            return false;
                        }
                    } else if !same {
                        app.new_tab_with_path(current, self.folder);
                        if app.state.focused_tile == current {
                            return false;
                        }
                    }
                    if reveal {
                        app.focus_handle.focus(window, cx);
                        // GPUI's generic activation synthesizes Alt. This
                        // verified handoff already granted foreground access.
                        if let Some(hwnd) = app.hwnd {
                            cx.foreground_executor()
                                .spawn(async move {
                                    fldr_win_space::integration::activate_reveal_window(hwnd);
                                })
                                .detach();
                        }
                    } else {
                        window.activate();
                    }
                    cx.notify();
                    true
                })
            })
            .unwrap_or(false)
    }
}

pub(crate) struct Followup {
    folder: PathBuf,
    pending: shell_selection::Pending,
}

impl Followup {
    fn request(&self, path: PathBuf) -> Option<Request> {
        if path.parent() != Some(self.folder.as_path())
            || fldr_core::vault::live::is_private(&path)
        {
            return None;
        }
        Request::new(path, true)
    }

    fn drain(self, mut deliver: impl FnMut(Request)) {
        while let Ok(path) = self.pending.items.recv_deadline(self.pending.until) {
            if let Some(item) = self.request(path) { deliver(item); }
        }
    }

    /// On cold launch the selection often arrives while settings and the
    /// saved sessions load. Resolve it before choosing a restored window.
    pub(crate) fn take_latest(&self, selection: &mut Option<PathBuf>) {
        while let Ok(path) = self.pending.items.try_recv() {
            if let Some(item) = self.request(path) { *selection = item.selection; }
        }
    }

    pub(crate) fn listen(self, cx: &mut GpuiApp) {
        cx.spawn(async move |cx| {
            while let Ok(path) = self.pending.items.recv_async().await {
                if let Some(item) = self.request(path) {
                    cx.update(|cx| item.dispatch(cx));
                }
            }
        }).detach();
    }
}

type Handoff = (Request, tokio::sync::oneshot::Sender<bool>);

fn start_listener(runtime: &Handle, name: String) -> io::Result<flume::Receiver<Handoff>> {
    let (tx, rx) = flume::bounded::<Handoff>(1);
    let mut options = ServerOptions::new();
    options.first_pipe_instance(true).reject_remote_clients(true);
    let mut listener = {
        let _guard = runtime.enter();
        options.create(&name)?
    };
    options.first_pipe_instance(false);
    runtime.spawn(async move {
        loop {
            if listener.connect().await.is_err() {
                break;
            }
            // Keep the name owned and a fresh instance listening while the
            // connected stream is in use. Its buffered EOF belongs to one peer.
            let Ok(next) = options.create(&name) else { break };
            let mut server = std::mem::replace(&mut listener, next);
            let _ = timeout(WAIT, async {
                if let Ok(Some(request)) = Request::read(&mut server).await {
                    let (reply, accepted) = tokio::sync::oneshot::channel();
                    if tx.send_async((request, reply)).await.is_ok() {
                        let _ = server.write_u8(accepted.await.unwrap_or(false) as u8).await;
                        // Disconnect discards unread bytes. Wait for the client to close.
                        let _ = server.read_u8().await;
                    }
                }
            })
            .await;
        }
    });
    Ok(rx)
}

pub(crate) fn listen(runtime: &Handle, cx: &mut GpuiApp) {
    let Ok(rx) = folder_pipe_name().and_then(|name| start_listener(runtime, name)) else { return };
    cx.spawn(async move |cx| {
        while let Ok((request, reply)) = rx.recv_async().await {
            if !reply.is_closed() {
                let _ = reply.send(cx.update(|cx| request.dispatch(cx)));
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_switches_preserve_the_entire_target() {
        let file = PathBuf::from(r"C:\Folder Name\中文 🗂, 50% & #.zip");
        for args in [
            vec!["--select".into(), file.clone()],
            vec!["/select,".into(), file.clone()],
            vec!["/SELECT".into(), file.clone()],
            vec![format!("/SeLeCt,{}", file.display()).into()],
        ] {
            let request = Request::parse(&args).unwrap();
            assert_eq!(request.folder, file.parent().unwrap());
            assert_eq!(request.selection.as_ref(), Some(&file));
        }
        let mut arg = OsString::from("/select,");
        let mut raw = OsString::from(r"C:\test\");
        raw.push(OsString::from_wide(&[0xd800, 65]));
        arg.push(&raw);
        assert_eq!(Request::parse(&[arg.into()]).unwrap().selection, Some(PathBuf::from(raw)));
    }

    #[tokio::test]
    async fn reveal_pipe_forwards_successive_requests_without_losing_the_item() {
        let name = format!(r"\\.\pipe\FLDR.RevealTest.{}", std::process::id());
        let rx = start_listener(&Handle::current(), name.clone()).unwrap();
        for arg in [r"/select,C:\folder\猫, # 1.txt", r"/select,C:\folder\second.txt", r"/select,C:\other\a.zip"] {
            let request = Request::parse(&[arg.into()]).unwrap();
            let receive = async {
                let (received, reply) = rx.recv_async().await.unwrap();
                assert_eq!(received.folder, request.folder);
                assert_eq!(received.selection, request.selection);
                reply.send(true).unwrap();
            };
            let result = timeout(WAIT, async { tokio::join!(request.send(&name), receive) }).await.unwrap();
            assert_eq!(result.0.unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn reveal_pipe_distinguishes_pending_and_ordinary_folders() {
        let name = format!(r"\\.\pipe\FLDR.RevealFolder.{}", std::process::id());
        let rx = start_listener(&Handle::current(), name.clone()).unwrap();
        for awaiting in [false, true] {
            let mut request = Request::parse(&["--open-folder".into(), r"C:\Downloads\.".into()]).unwrap();
            request.awaiting_selection = awaiting;
            let receive = async {
                let (received, reply) = rx.recv_async().await.unwrap();
                assert_eq!(received.folder, Path::new(r"C:\Downloads"));
                assert_eq!(received.awaiting_selection, awaiting);
                assert!(received.selection.is_none());
                reply.send(true).unwrap();
            };
            let result = timeout(WAIT, async { tokio::join!(request.send(&name), receive) }).await.unwrap();
            assert_eq!(result.0.unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn reveal_pipe_handles_a_burst_without_discarding_or_replaying_requests() {
        let name = format!(r"\\.\pipe\FLDR.RevealBurst.{}", std::process::id());
        let rx = start_listener(&Handle::current(), name.clone()).unwrap();
        let requests = [
            PathBuf::from(r"C:\Downloads\konto 1.zip"),
            PathBuf::from(r"C:\lokalny folder\żółć.css"),
            PathBuf::from(r"C:\Downloads")
                .join("Zażółć ".repeat(25) + "A")
                .join("folder ".repeat(15) + "B")
                .join("résumé, 3.txt"),
        ]
        .map(|file| Request::parse(&["--select".into(), file]).unwrap());
        let receive = async {
            let mut expected: Vec<_> = requests
                .iter()
                .map(|r| r.selection.clone().unwrap())
                .collect();
            for _ in 0..requests.len() {
                let (received, reply) = rx.recv_async().await.unwrap();
                let path = received.selection.unwrap();
                assert_eq!(received.folder, path.parent().unwrap());
                let index = expected.iter().position(|p| *p == path).unwrap();
                expected.remove(index);
                reply.send(true).unwrap();
            }
            assert!(expected.is_empty());
        };
        // A single Tokio worker polls all clients in the same turn before
        // accepting the first connection, forcing ERROR_PIPE_BUSY on peers.
        timeout(WAIT, async {
            let (first, second, third, ()) = tokio::join!(
                requests[0].send(&name),
                requests[1].send(&name),
                requests[2].send(&name),
                receive
            );
            for result in [first, second, third] {
                assert_eq!(result.unwrap(), 1);
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn reveal_followup_checks_parent_and_uses_latest_before_window_restore() {
        let (tx, items) = flume::bounded(4);
        let next = Followup {
            folder: PathBuf::from(r"C:\Downloads"),
            pending: shell_selection::Pending { items, until: std::time::Instant::now() + WAIT },
        };
        let mut selection = None;
        tx.send(PathBuf::from(r"D:\Downloads\other.txt")).unwrap();
        tx.send(PathBuf::from(r"C:\Downloads\nested\other.txt")).unwrap();
        next.take_latest(&mut selection);
        assert!(selection.is_none());
        tx.send(PathBuf::from(r"C:\Downloads\first.css")).unwrap();
        let last = PathBuf::from(r"C:\Downloads\Zażółć, 2.css");
        tx.send(last.clone()).unwrap();
        next.take_latest(&mut selection);
        assert_eq!(selection, Some(last));
    }

    #[test]
    fn reveal_forwarding_process_delivers_late_item_once_then_stops() {
        let (tx, items) = flume::bounded(4);
        let next = Followup {
            folder: PathBuf::from(r"C:\Downloads"),
            pending: shell_selection::Pending { items, until: std::time::Instant::now() + WAIT },
        };
        let wanted = PathBuf::from(r"C:\Downloads\żółć 50% & 1.css");
        tx.send(wanted.clone()).unwrap();
        tx.send(PathBuf::from(r"C:\elsewhere\other.css")).unwrap();
        drop(tx);
        let mut routed = Vec::new();
        next.drain(|r| routed.push(r.selection.unwrap()));
        assert_eq!(routed, [wanted]);
    }

    #[test]
    fn reveal_never_infers_an_item_from_a_folder_verb() {
        let request = Request::parse(&["--open-folder".into(), r"C:\Downloads\.".into()]).unwrap();
        assert_eq!(request.folder, Path::new(r"C:\Downloads"));
        assert_eq!(request.selection, None);
        assert!(Request::parse(&["/select,".into()]).is_none());
        assert!(Request::parse(&["--select".into(), "".into()]).is_none());
        assert!(Request::parse(&["--select".into(), r"C:\".into()]).is_none());
        assert!(Request::parse(&[r"C:\Downloads".into()]).is_none());
        assert!(Request::parse(&["--select".into(), "a".into(), "b".into()]).is_none());
    }
}
