use super::*;
use russh::{
    client,
    keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate},
};
use std::sync::OnceLock;

struct Verify {
    trusted: Option<String>,
    observed: Arc<OnceLock<String>>,
}

impl client::Handler for Verify {
    type Error = russh::Error;
    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let fp = format!("{} {}", key.algorithm(), key.fingerprint(HashAlg::Sha256));
        let _ = self.observed.set(fp.clone());
        Ok(self.trusted.as_ref() == Some(&fp))
    }
}

pub(super) struct Session {
    pub files: RawSftpSession,
    pub replace: bool,
    _transport: client::Handle<Verify>,
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.files.close_session();
    }
}

pub(super) async fn open(p: &Profile, secret: Secret) -> Result<Session> {
    let trusted = credentials::known(p.clone()).await?;
    let observed = Arc::new(OnceLock::new());
    let config = client::Config {
        inactivity_timeout: Some(Duration::from_secs(75)),
        ..Default::default()
    };
    let mut transport = match client::connect(
        Arc::new(config),
        (p.host.as_str(), p.port),
        Verify {
            trusted: trusted.clone(),
            observed: observed.clone(),
        },
    )
    .await
    {
        Ok(t) => t,
        Err(_) => {
            if let Some(fp) = observed.get() {
                match trusted {
                    None => return Err(Failure::Trust(fp.clone())),
                    Some(old) if &old != fp => {
                        return Err("SSH HOST KEY CHANGED. Connection blocked.".into())
                    }
                    _ => {}
                }
            }
            return Err("SSH connection or host verification failed".into());
        }
    };
    let auth = if let Some(path) = p.key_file.clone() {
        let key = tokio::task::spawn_blocking(move || {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.is_file() || meta.len() > 1024 * 1024 {
                return None;
            }
            russh::keys::load_secret_key(path, (!secret.is_empty()).then_some(secret.as_str())).ok()
        })
        .await
        .ok()
        .flatten()
        .ok_or("Cannot load private key. Check file and passphrase.")?;
        let alg = transport
            .best_supported_rsa_hash()
            .await
            .map_err(|_| "SSH signature negotiation failed")?
            .flatten();
        transport
            .authenticate_publickey(
                p.user.clone(),
                PrivateKeyWithHashAlg::new(Arc::new(key), alg),
            )
            .await
    } else {
        transport
            .authenticate_password(p.user.clone(), secret.as_str())
            .await
    };
    if !auth.is_ok_and(|r| r.success()) {
        return Err("SSH authentication failed".into());
    }
    let channel = transport
        .channel_open_session()
        .await
        .map_err(|_| "SSH channel unavailable")?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|_| "SFTP subsystem unavailable")?;
    let files = RawSftpSession::new(channel.into_stream());
    files.set_timeout(30);
    let version = files.init().await.map_err(|_| "SFTP negotiation failed")?;
    let replace = version
        .extensions
        .get("posix-rename@openssh.com")
        .is_some_and(|s| s == "1");
    Ok(Session {
        files,
        replace,
        _transport: transport,
    })
}

pub(super) async fn list(s: &RawSftpSession, dir: &RemotePath) -> Result<Vec<Entry>> {
    let h = s
        .opendir(dir.as_str().to_owned())
        .await
        .map_err(|_| "Cannot open SFTP directory")?
        .handle;
    let mut rows = Vec::new();
    let mut bytes = 0;
    loop {
        let batch = match s.readdir(h.clone()).await {
            Ok(batch) => batch,
            Err(e) if eof(&e) => break,
            Err(_) => return Err("SFTP directory listing interrupted".into()),
        };
        if batch.files.is_empty() {
            return Err("Invalid empty SFTP response".into());
        }
        for file in batch.files {
            let name = file
                .filename
                .to_str()
                .map_err(|_| "Unsupported non-UTF-8 SFTP filename")?;
            if matches!(name, "." | "..") {
                continue;
            }
            if rows.len() >= LIMIT {
                return Err("Directory exceeds 50,000 entries".into());
            }
            bytes += dir.as_str().len() + 1 + name.len();
            if bytes > 32 * 1024 * 1024 {
                return Err("SFTP listing too large".into());
            }
            let kind = file.attrs.file_type();
            rows.push(Entry {
                path: dir.child(name)?,
                directory: kind.is_dir(),
                link: !kind.is_dir() && !kind.is_file(),
                bytes: if kind.is_file() {
                    file.attrs.size
                } else {
                    None
                },
                modified: file.attrs.mtime.map(i64::from),
            });
        }
    }
    s.close(h)
        .await
        .map_err(|_| "SFTP directory close failed")?;
    Ok(rows)
}
