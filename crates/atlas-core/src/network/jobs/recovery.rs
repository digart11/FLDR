//! Per-file recovery. Keys bind the account, endpoints and direction without
//! persisting login data. Only generated sibling staging names can be resumed.
use super::*;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncSeekExt;

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    token: String,
    size: u64,
    modified: Option<i128>,
    created: Option<u128>,
    offset: u64,
    digest: [u8; 32],
    restart_only: bool,
}
impl Record {
    fn new(size: Option<u64>, modified: Option<i128>, created: Option<u128>) -> Self {
        Self {
            token: uuid::Uuid::new_v4().to_string(),
            size: size.unwrap_or(u64::MAX),
            modified,
            created,
            offset: 0,
            digest: [0; 32],
            restart_only: false,
        }
    }
    fn matches(&self, other: &Self) -> bool {
        !self.restart_only
            && self.size != u64::MAX
            && self.size == other.size
            && self.modified.is_some()
            && self.modified == other.modified
            && self.created == other.created
    }
    fn name(&self) -> String {
        format!(".fldr-{}.part", self.token)
    }
    pub(super) async fn checkpoint(
        &mut self,
        slot: &Slot,
        offset: u64,
        hash: &Sha256,
    ) -> Result<()> {
        if self.offset == 0 || offset - self.offset >= 4 * 1024 * 1024 {
            self.offset = offset;
            self.digest = hash.clone().finalize().into();
            slot.save(self).await?;
        }
        Ok(())
    }
    pub(super) async fn reject(&mut self, slot: &Slot) -> Failure {
        self.restart_only = true;
        let _ = slot.save(self).await;
        Failure::Message("Resume refused or interrupted. Repeat this transfer and choose Restart.")
    }
}
pub(super) struct Slot {
    path: PathBuf,
    _guard: Arc<std::fs::File>,
}
impl Slot {
    pub(super) async fn open(
        p: &Profile,
        local: &Path,
        remote: &RemotePath,
        upload: bool,
    ) -> Result<Self> {
        let mut hash = Sha256::new();
        for value in [
            p.host.as_bytes(),
            p.user.as_bytes(),
            local.as_os_str().as_encoded_bytes(),
            remote.as_str().as_bytes(),
        ] {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        }
        hash.update(format!("{:?}:{}:{upload}", p.protocol, p.port));
        let id = p.id.clone();
        let key = format!("{:x}", hash.finalize());
        tokio::task::spawn_blocking(move || {
            let path = journal::directory(&id).join(key).with_extension("resume");
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.share_mode(0).custom_flags(0x04000000); // FILE_FLAG_DELETE_ON_CLOSE
            }
            let guard = options
                .open(path.with_extension("lock"))
                .map_err(|_| "Recovery file unavailable or already in use")?;
            guard
                .try_lock()
                .map_err(|_| "Another transfer owns this staging file")?;
            Ok(Self {
                path,
                _guard: Arc::new(guard),
            })
        })
        .await
        .map_err(|_| "Recovery worker stopped")?
    }
    async fn save(&self, r: &Record) -> Result<()> {
        let path = self.path.clone();
        let data = serde_json::to_vec(r).map_err(|_| "Invalid recovery record")?;
        let guard = self._guard.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            crate::util::config::write_atomic(&path, &data)
        })
        .await
        .map_err(|_| "Recovery worker stopped")?
        .map_err(|_| "Cannot save transfer checkpoint".into())
    }
    async fn read(&self) -> Option<Record> {
        let file = fs::File::open(&self.path).await.ok()?;
        let mut buf = Vec::new();
        file.take(2048).read_to_end(&mut buf).await.ok()?;
        let r: Record = serde_json::from_slice(&buf).ok()?;
        (uuid::Uuid::parse_str(&r.token).ok()?.to_string() == r.token).then_some(r)
    }
    pub(super) async fn clear(&self) {
        let _ = fs::remove_file(&self.path).await;
    }
}

async fn hash_prefix(file: &mut fs::File, n: u64) -> Result<Sha256> {
    file.rewind()
        .await
        .map_err(|_| "Cannot rewind local file")?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    let mut left = n;
    while left > 0 {
        let count = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..count])
            .await
            .map_err(|_| "Partial file changed")?;
        hash.update(&buf[..count]);
        left -= count as u64;
    }
    Ok(hash)
}

impl Job {
    async fn choose_resume(&mut self, valid: bool, n: u64) -> Result<bool> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let text = if valid {
            format!("{} · {} verified bytes", self.progress.filename, n)
        } else {
            format!(
                "{} · Cannot verify partial transfer",
                self.progress.filename
            )
        };
        self.events
            .send_async(Event::Resume(text, valid, tx))
            .await
            .map_err(|_| "Transfer closed")?;
        match timeout(Duration::from_secs(60), rx).await {
            Ok(Ok(Conflict::Resume)) if valid => Ok(true),
            Ok(Ok(Conflict::Restart)) => Ok(false),
            _ => Err("Resume cancelled. Partial data retained.".into()),
        }
    }
    pub(super) fn credit(&mut self, n: u64) {
        if n == 0 {
            return;
        }
        self.progress.bytes += n;
        self.sampled = self.progress.bytes;
        self.last = Instant::now();
        self.progress.rate = 0;
        let _ = self.events.try_send(Event::Progress(self.progress.clone()));
    }
    pub(super) async fn staged_download(
        &mut self,
        slot: &Slot,
        parent: &Path,
        row: &Entry,
    ) -> Result<(fs::File, PathBuf, Record, u64, Sha256)> {
        let mut record = Record::new(row.bytes, row.modified.map(i128::from), None);
        let mut prefix = None;
        if let Some(old) = slot.read().await {
            let path = parent.join(old.name());
            if old.matches(&record) && old.offset > 0 && old.offset < old.size {
                let mut opts = fs::OpenOptions::new();
                opts.read(true);
                #[cfg(windows)]
                opts.share_mode(1).custom_flags(0x00200000);
                if let Ok(mut f) = opts.open(&path).await {
                    let meta = f.metadata().await.map_err(|_| "Cannot inspect partial")?;
                    if safety::ordinary(&meta).is_ok()
                        && meta.len() >= old.offset
                        && meta.len() <= old.size
                    {
                        let h = hash_prefix(&mut f, old.offset).await?;
                        if <[u8; 32]>::from(h.clone().finalize()) == old.digest {
                            prefix = Some((f, h));
                        }
                    }
                }
            }
            if !self.choose_resume(prefix.is_some(), old.offset).await? {
                prefix = None;
            }
            if prefix.is_some() {
                record.offset = old.offset;
                record.digest = old.digest;
            }
        }
        // Copy the authenticated prefix into a new exclusive staging file. Never
        // truncate a path reopened from a journal, even if it is a hard link.
        let path = parent.join(record.name());
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(windows)]
        opts.share_mode(1);
        let mut out = opts
            .open(&path)
            .await
            .map_err(|_| "Cannot create download staging file")?;
        let mut hash = Sha256::new();
        if let Some((mut file, h)) = prefix {
            file.rewind().await.map_err(|_| "Cannot rewind partial")?;
            let n = tokio::io::copy(&mut file.take(record.offset), &mut out)
                .await
                .map_err(|_| "Cannot restore partial")?;
            if n != record.offset {
                return Err("Partial changed while restoring".into());
            }
            hash = h;
        }
        let offset = record.offset;
        slot.save(&record).await?;
        Ok((out, path, record, offset, hash))
    }

    pub(super) async fn staged_upload(
        &mut self,
        slot: &Slot,
        parent: &RemotePath,
        input: &mut fs::File,
        meta: &std::fs::Metadata,
    ) -> Result<(RemotePath, Record, u64, Sha256)> {
        let stamp = |time: std::io::Result<std::time::SystemTime>| {
            time.ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|t| t.as_nanos())
        };
        let record = Record::new(
            Some(meta.len()),
            stamp(meta.modified()).map(|v| v as i128),
            stamp(meta.created()),
        );
        if let Some(mut old) = slot.read().await {
            let temp = parent.child(&old.name())?;
            let mut verified = None;
            if old.matches(&record) {
                let row = self
                    .session
                    .list(parent)
                    .await?
                    .into_iter()
                    .find(|e| e.path == temp && !e.directory && !e.link);
                if let Some(len) = row
                    .as_ref()
                    .and_then(|e| e.bytes)
                    .filter(|n| *n > 0 && *n < meta.len())
                {
                    self.current(&self.progress.filename.clone(), "Verifying upload");
                    let hash = hash_prefix(input, len).await?;
                    let Ok(digest) = self.session.remote_hash(&temp, len).await else {
                        return Err(old.reject(slot).await);
                    };
                    if digest == <[u8; 32]>::from(hash.clone().finalize()) {
                        verified = Some((len, hash, row));
                    }
                }
            }
            if self
                .choose_resume(verified.is_some(), verified.as_ref().map_or(0, |v| v.0))
                .await?
            {
                if let Some((len, h, row)) = verified {
                    if self
                        .session
                        .list(parent)
                        .await?
                        .into_iter()
                        .find(|e| e.path == temp)
                        != row
                    {
                        return Err("Partial changed before resume".into());
                    }
                    return Ok((temp, old, len, h));
                }
            }
            input.rewind().await.map_err(|_| "Cannot restart upload")?;
        }
        slot.save(&record).await?;
        Ok((parent.child(&record.name())?, record, 0, Sha256::new()))
    }
}

impl Session {
    pub(super) async fn remote_hash(&mut self, path: &RemotePath, size: u64) -> Result<[u8; 32]> {
        let mut hash = Sha256::new();
        let mut n = 0;
        match self {
            Session::Ftp(f) => {
                let mut input = timeout(WAIT, f.retr_as_stream(path.as_str()))
                    .await
                    .map_err(|_| "Partial verification timeout")?
                    .map_err(|_| "Cannot read staged upload. Restart required.")?;
                let mut buf = vec![0; 128 * 1024];
                loop {
                    let count = timeout(WAIT, input.read(&mut buf))
                        .await
                        .map_err(|_| "Verification stalled")?
                        .map_err(|_| "Verification read failed")?;
                    if count == 0 {
                        break;
                    }
                    n += count as u64;
                    if n > size {
                        return Err("Staged size changed".into());
                    }
                    hash.update(&buf[..count]);
                }
                timeout(WAIT, input.finish())
                    .await
                    .map_err(|_| "Verification timed out")?
                    .map_err(|_| "Server did not confirm verification")?;
            }
            Session::Ssh(s) => {
                let h = s
                    .files
                    .open(
                        path.as_str().to_owned(),
                        OpenFlags::READ,
                        FileAttributes::empty(),
                    )
                    .await
                    .map_err(|_| "Cannot verify staged upload")?
                    .handle;
                loop {
                    match s.files.read(h.clone(), n, 32768).await {
                        Ok(d) if !d.data.is_empty() => {
                            n += d.data.len() as u64;
                            if n > size {
                                return Err("Staged size changed".into());
                            }
                            hash.update(&d.data);
                        }
                        Err(e) if eof(&e) => break,
                        _ => return Err("SFTP verification failed".into()),
                    }
                }
                s.files
                    .close(h)
                    .await
                    .map_err(|_| "SFTP verification close failed")?;
            }
        }
        if n != size {
            return Err("Staged size mismatch".into());
        }
        Ok(hash.finalize().into())
    }
}
