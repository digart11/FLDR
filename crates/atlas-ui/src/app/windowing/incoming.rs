//! Explicit filesystem requests only. No shell execution or command forwarding.
use super::registered;
use atlas_win_space::integration::{folder_pipe_name, verify_folder_peer};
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
}

impl Request {
    pub fn parse(args: &[PathBuf]) -> Option<Self> {
        let [flag, path] = args else { return None };
        let select = flag == Path::new("--select");
        if !select && flag != Path::new("--open-folder") {
            return None;
        }
        Self::new(std::path::absolute(path).ok()?, select)
    }

    fn new(path: PathBuf, select: bool) -> Option<Self> {
        if !path.is_absolute() || path.as_os_str().encode_wide().any(|c| c == 0) {
            return None;
        }
        let path = atlas_core::fs::paths::normalize_wsl_unc_path(path);
        let folder = if select {
            path.parent()?.to_owned()
        } else {
            path.clone()
        };
        if atlas_core::vault::live::is_private(&folder) {
            return None;
        }
        Some(Self {
            folder,
            selection: select.then_some(path),
        })
    }

    pub fn forward(&self, runtime: &Handle) -> bool {
        runtime.block_on(async { matches!(timeout(WAIT, self.send()).await, Ok(Ok(1))) })
    }

    async fn send(&self) -> io::Result<u8> {
        let mut client = ClientOptions::new().open(folder_pipe_name()?)?;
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
        client.write_u8(self.selection.is_some() as u8).await?;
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
        if select > 1 || size == 0 || size % 2 != 0 {
            return Ok(None);
        }
        let mut bytes = vec![0; size];
        server.read_exact(&mut bytes).await?;
        let words: Vec<_> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(Self::new(OsString::from_wide(&words).into(), select == 1))
    }

    fn dispatch(self, cx: &mut GpuiApp) -> bool {
        let windows = registered(cx);
        let active = cx.active_window();
        let Some(target) = windows
            .iter()
            .find(|w| Some(w.handle) == active)
            .or_else(|| windows.first())
        else {
            return false;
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
                        || self.selection.is_some() && app.pending_select.is_some()
                    {
                        return false;
                    }
                    let current = app.state.focused_tile;
                    let same = app
                        .tab_data_for(current)
                        .and_then(|tab| tab.location.fs_dir())
                        == Some(&self.folder);
                    if !same || self.selection.is_some() {
                        app.new_tab_with_path(current, self.folder);
                        let id = app.state.focused_tile;
                        if id == current {
                            return false;
                        }
                        if let Some(path) = self.selection {
                            app.pending_select = Some((id, path));
                        }
                    }
                    window.activate();
                    cx.notify();
                    true
                })
            })
            .unwrap_or(false)
    }
}

pub(crate) fn listen(runtime: &Handle, cx: &mut GpuiApp) {
    let Ok(name) = folder_pipe_name() else { return };
    let (tx, rx) = flume::bounded::<(Request, tokio::sync::oneshot::Sender<bool>)>(1);
    runtime.spawn(async move {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(true)
            .reject_remote_clients(true);
        let Ok(mut server) = options.create(&name) else {
            return;
        };
        loop {
            if server.connect().await.is_err() {
                break;
            }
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
            if server.disconnect().is_err() {
                break;
            }
        }
    });
    cx.spawn(async move |cx| {
        while let Ok((request, reply)) = rx.recv_async().await {
            if !reply.is_closed() {
                let _ = reply.send(cx.update(|cx| request.dispatch(cx)));
            }
        }
    })
    .detach();
}
