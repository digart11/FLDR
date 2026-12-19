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
        let Ok(name) = folder_pipe_name() else { return false };
        runtime.block_on(async { matches!(timeout(WAIT, self.send(&name)).await, Ok(Ok(1))) })
    }

    async fn send(&self, name: &str) -> io::Result<u8> {
        let mut client = ClientOptions::new().open(name)?;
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
                    {
                        return false;
                    }
                    let current = app.state.focused_tile;
                    let same = app
                        .tab_data_for(current)
                        .and_then(|tab| tab.location.fs_dir())
                        == Some(&self.folder);
                    if let Some(path) = self.selection {
                        if !app.open_reveal(self.folder, path, cx) {
                            return false;
                        }
                    } else if !same {
                        app.new_tab_with_path(current, self.folder);
                        if app.state.focused_tile == current {
                            return false;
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
