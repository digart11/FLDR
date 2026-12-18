use super::*;
mod recovery;
use recovery::Slot;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    Ask,
    Resume,
    Restart,
    Skip,
    Keep,
    Replace,
    Cancel,
}

#[derive(Clone)]
pub enum Operation {
    Upload(Vec<PathBuf>, RemotePath),
    Download(Vec<Entry>, PathBuf),
    Rename(RemotePath, RemotePath),
    Move(Vec<Entry>, RemotePath),
    Delete(Vec<Entry>, bool),
    Create(RemotePath),
}

#[derive(Clone, Default)]
pub struct Progress {
    pub bytes: u64,
    pub total: Option<u64>,
    pub finished: usize,
    pub skipped: usize,
    pub filename: String,
    pub items: Option<usize>,
    pub recursive: bool,
    pub rate: u64,
    pub status: &'static str,
}

pub enum Event {
    Progress(Progress),
    Resume(String, bool, tokio::sync::oneshot::Sender<Conflict>),
    Conflict(String, bool, tokio::sync::oneshot::Sender<Conflict>),
}

pub fn local_name(name: &str) -> Result<()> {
    RemotePath::validate(name)?;
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    if name.contains([':', '*', '?', '"', '<', '>', '|'])
        || name.ends_with([' ', '.'])
        || matches!(
            stem.as_str(),
            "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
        })
        || name.encode_utf16().count() > 255
    {
        return Err("Name is unsupported on Windows. Rename it first.".into());
    }
    Ok(())
}

#[cfg(feature = "provider-host")]
pub use crate::cloud::control::TransferControl;
use crate::fs::transfer_safety as safety;
#[cfg(not(feature = "provider-host"))]
pub use crate::network_control::TransferControl;
use std::time::Instant;
use tokio::fs;

struct Job {
    session: Session,
    events: flume::Sender<Event>,
    progress: Progress,
    last: Instant,
    allow_ftp: bool,
    verified_parent: Option<RemotePath>,
    visited: usize,
    listed_bytes: usize,
    profile: Profile,
    sampled: u64,
}

impl Access {
    pub async fn run(
        &self,
        op: Operation,
        events: flume::Sender<Event>,
        stop: TransferControl,
    ) -> Result<Progress> {
        let _permit = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err("Cancelled".into()),
            p = JOBS.acquire() => p.map_err(|_|"Queue closed")?,
        };
        let session = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err("Cancelled".into()),
            s = self.open() => s?,
        };
        let mut job = Job {
            session,
            events,
            progress: Progress::default(),
            last: Instant::now(),
            allow_ftp: self.profile.ftp_no_replace,
            verified_parent: None,
            visited: 0,
            listed_bytes: 0,
            profile: self.profile.clone(),
            sampled: 0,
        };
        job.progress.items = match &op {
            Operation::Upload(items, _) => Some(items.len()),
            Operation::Download(items, _)
            | Operation::Move(items, _)
            | Operation::Delete(items, _) => Some(items.len()),
            _ => Some(1),
        };
        job.progress.status = "Preparing";
        let read_only = matches!(op, Operation::Download(..));
        let marker = journal::begin(self.profile.id.clone(), &op).await?;
        let outcome = tokio::select! {
            biased;
            _ = stop.cancelled() => Err(if read_only { "Cancelled; check completed files".into() }
                else { "Cancelled; remote outcome uncertain. Refresh before retrying.".into() }),
            r = job.execute(op) => r,
        };
        if !matches!(outcome, Err(Failure::Unknown)) {
            let _ = fs::remove_file(marker).await;
        }
        if outcome.is_err() {
            let _ = job.events.try_send(Event::Progress(job.progress.clone()));
        }
        outcome?;
        Ok(job.progress)
    }
}

fn alternate(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() => format!("{base} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

async fn guarded(path: &Path) -> Result<safety::Parents> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || safety::parents(&path))
        .await
        .map_err(|_| "Path validation failed")?
        .map_err(|_| "Inaccessible parent or reparse point".into())
}

impl Job {
    fn count(&mut self, depth: usize) -> Result<()> {
        self.visited += 1;
        if depth > 48 || self.visited > LIMIT {
            return Err("Operation exceeds depth or item limit".into());
        }
        Ok(())
    }
    fn current(&mut self, name: &str, status: &'static str) {
        let first = self.progress.filename.is_empty();
        self.progress.filename = name.to_owned();
        self.progress.status = status;
        if first || status == "Verifying upload" {
            let _ = self.events.try_send(Event::Progress(self.progress.clone()));
        } else {
            self.progress(0);
        }
    }
    fn progress(&mut self, n: usize) {
        self.progress.bytes += n as u64;
        if self.last.elapsed() >= Duration::from_millis(125)
            || self.sampled == 0 && self.progress.bytes > 0
        {
            let rate = ((self.progress.bytes - self.sampled) as f64
                / self.last.elapsed().as_secs_f64().max(0.01)) as u64;
            self.progress.rate = if self.progress.rate == 0 {
                rate
            } else {
                (self.progress.rate * 3 + rate) / 4
            };
            self.sampled = self.progress.bytes;
            let _ = self.events.try_send(Event::Progress(self.progress.clone()));
            self.last = Instant::now();
        }
    }
    async fn conflict(&mut self, name: &str, replace: bool) -> Result<Conflict> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.events
            .send_async(Event::Conflict(name.to_owned(), replace, tx))
            .await
            .map_err(|_| "Transfer closed")?;
        let decision = timeout(Duration::from_secs(60), rx).await.map_err(|_| {
            "Conflict decision timed out after 60 seconds. No replacement attempted."
        })?;
        match decision.ok() {
            Some(Conflict::Skip) => {
                self.progress.skipped += 1;
                Ok(Conflict::Skip)
            }
            Some(Conflict::Keep) => Ok(Conflict::Keep),
            Some(Conflict::Replace) if replace => Ok(Conflict::Replace),
            _ => Err("Cancelled at destination conflict".into()),
        }
    }

    async fn target(
        &mut self,
        p: &RemotePath,
        file: bool,
    ) -> Result<Option<(RemotePath, Option<Entry>)>> {
        let parent = p.parent().ok_or("Cannot replace remote root")?;
        let rows = self.session.list(&parent).await?;
        let Some(previous) = rows.iter().find(|e| &e.path == p) else {
            return Ok(Some((p.clone(), None)));
        };
        let can_replace = file
            && !previous.directory
            && !previous.link
            && previous.bytes.is_some()
            && previous.modified.is_some()
            && matches!(&self.session,Session::Ssh(s) if s.replace);
        match self.conflict(p.name(), can_replace).await? {
            Conflict::Skip => Ok(None),
            Conflict::Replace => Ok(Some((p.clone(), Some(previous.clone())))),
            Conflict::Keep => {
                let names: std::collections::HashSet<_> =
                    rows.iter().map(|e| e.path.name()).collect();
                for n in 2..=50002 {
                    let name = alternate(p.name(), n);
                    if !names.contains(name.as_str()) {
                        return Ok(Some((parent.child(&name)?, None)));
                    }
                }
                Err("No available name".into())
            }
            _ => Err("Cancelled".into()),
        }
    }

    async fn check_publication(&mut self, parent: &RemotePath) -> Result<()> {
        if let Session::Ftp(f) = &mut self.session {
            if !self.allow_ftp {
                return Ok(());
            }
            if self.verified_parent.as_ref() != Some(parent) {
                ftp::verify_rename(f, parent).await?;
                self.verified_parent = Some(parent.clone());
            }
        }
        Ok(())
    }

    async fn publish(
        &mut self,
        src: &RemotePath,
        dst: &RemotePath,
        expected: Option<Entry>,
    ) -> Result<()> {
        let parent = dst.parent().ok_or("Invalid destination")?;
        self.check_publication(&parent).await?;
        let now = self
            .session
            .list(&parent)
            .await?
            .into_iter()
            .find(|e| &e.path == dst);
        if now != expected {
            return Err("Destination changed; transfer stopped".into());
        }
        self.session.rename(src, dst, expected.is_some()).await
    }

    async fn execute(&mut self, op: Operation) -> Result<()> {
        match op {
            Operation::Create(p) => {
                if let Some((dst, _)) = self.target(&p, false).await? {
                    self.session.mkdir(&dst).await?;
                    self.progress.finished += 1;
                }
            }
            Operation::Rename(src, dst) => self.move_one(src, dst).await?,
            Operation::Move(rows, parent) => {
                for row in rows {
                    let dst = parent.child(row.path.name())?;
                    self.move_one(row.path, dst).await?;
                }
            }
            Operation::Delete(rows, recursive) => {
                for row in rows {
                    self.delete(row, recursive, 0).await?;
                }
            }
            Operation::Download(rows, parent) => {
                self.progress.total = rows.iter().try_fold(0u64, |n, e| n.checked_add(e.bytes?));
                if !parent.is_absolute()
                    || crate::vault::is_private_path(&parent)
                    || crate::vault::live::is_private(&parent)
                {
                    return Err("Unsafe download destination".into());
                }
                for row in rows {
                    self.download(row, &parent, 0).await?;
                }
            }
            Operation::Upload(paths, parent) => {
                let mut total = Some(0u64);
                for path in &paths {
                    let meta = fs::symlink_metadata(path)
                        .await
                        .map_err(|_| "Source unavailable")?;
                    total = total
                        .and_then(|n| n.checked_add(meta.len()))
                        .filter(|_| meta.is_file());
                }
                self.progress.total = total;
                for path in paths {
                    self.upload(path, &parent, 0).await?;
                }
            }
        }
        Ok(())
    }

    async fn move_one(&mut self, src: RemotePath, dst: RemotePath) -> Result<()> {
        if src.parent().is_none() || dst.below(&src) {
            return Err("Invalid move destination".into());
        }
        if let Some((dst, _)) = self.target(&dst, false).await? {
            self.publish(&src, &dst, None).await?;
            self.progress.finished += 1;
        }
        Ok(())
    }

    async fn children(&mut self, path: &RemotePath) -> Result<Vec<Entry>> {
        let children = self.session.list(path).await?;
        self.listed_bytes += children
            .iter()
            .map(|e| e.path.as_str().len() + std::mem::size_of::<Entry>())
            .sum::<usize>();
        if self.listed_bytes > 64 * 1024 * 1024 || self.visited + children.len() > LIMIT {
            return Err("Remote tree exceeds safe limits".into());
        }
        self.progress.recursive = true;
        self.progress.items = self.progress.items.map(|n| n + children.len());
        Ok(children)
    }
    async fn delete(&mut self, row: Entry, recursive: bool, depth: usize) -> Result<()> {
        self.count(depth)?;
        if row.link || row.path.parent().is_none() {
            return Err("Cannot delete links or root".into());
        }
        if recursive && row.directory {
            self.require_dir(&row.path).await?;
            let children = self.children(&row.path).await?;
            for child in children {
                Box::pin(self.delete(child, true, depth + 1)).await?;
            }
        }
        self.session.remove(&row.path, row.directory).await?;
        self.progress.finished += 1;
        self.progress(0);
        Ok(())
    }

    async fn require_dir(&mut self, p: &RemotePath) -> Result<()> {
        match &mut self.session {
            Session::Ssh(s) => {
                let attrs = s
                    .files
                    .lstat(p.as_str().to_owned())
                    .await
                    .map_err(|_| "Cannot verify SFTP folder")?
                    .attrs;
                if !attrs.file_type().is_dir() {
                    return Err("Folder changed or is a link".into());
                }
            }
            Session::Ftp(_) => {
                if !self
                    .session
                    .list(&p.parent().ok_or("Invalid folder")?)
                    .await?
                    .iter()
                    .any(|e| &e.path == p && e.directory && !e.link)
                {
                    return Err("FTP folder changed or is a link".into());
                }
            }
        }
        Ok(())
    }

    async fn download(&mut self, row: Entry, parent: &Path, depth: usize) -> Result<()> {
        self.count(depth)?;
        if row.link {
            return Err("Links and special files cannot be downloaded".into());
        }
        let name = row.path.name();
        self.current(name, "Downloading");
        local_name(name)?;
        let mut dst = parent.join(name);
        let _parents = guarded(&dst).await?;
        if fs::try_exists(&dst)
            .await
            .map_err(|_| "Cannot inspect destination")?
        {
            if self.conflict(name, false).await? == Conflict::Skip {
                self.progress.total = self
                    .progress
                    .total
                    .zip(row.bytes)
                    .map(|(t, n)| t.saturating_sub(n));
                return Ok(());
            }
            for n in 2..=50002 {
                dst = parent.join(alternate(name, n));
                if !fs::try_exists(&dst)
                    .await
                    .map_err(|_| "Cannot inspect destination")?
                {
                    break;
                }
            }
        }
        if row.directory {
            self.require_dir(&row.path).await?;
            fs::create_dir(&dst)
                .await
                .map_err(|_| "Cannot create destination folder")?;
            self.progress.total = None;
            for child in self.children(&row.path).await? {
                Box::pin(self.download(child, &dst, depth + 1)).await?;
            }
        } else {
            let slot = Slot::open(&self.profile, &dst, &row.path, false).await?;
            let (mut out, temp, mut record, offset, mut hash) =
                self.staged_download(&slot, parent, &row).await?;
            let start = self.progress.bytes;
            self.credit(offset);
            if offset > 0 {
                let now = self
                    .session
                    .list(&row.path.parent().ok_or("Invalid file")?)
                    .await?
                    .into_iter()
                    .find(|e| e.path == row.path);
                if now.as_ref() != Some(&row) {
                    return Err(record.reject(&slot).await);
                }
            }
            match &mut self.session {
                Session::Ftp(f) => {
                    if offset > 0 {
                        f.resume_transfer(usize::try_from(offset).map_err(|_| "Offset too large")?)
                            .await
                            .map_err(|_| "Cannot set FTP offset")?;
                    }
                    let mut input = match timeout(WAIT, f.retr_as_stream(row.path.as_str())).await {
                        Ok(Ok(stream)) => stream,
                        _ if offset > 0 => return Err(record.reject(&slot).await),
                        _ => return Err("FTP download failed or timed out".into()),
                    };
                    let mut chunk = vec![0; 128 * 1024];
                    loop {
                        let n = timeout(WAIT, input.read(&mut chunk))
                            .await
                            .map_err(|_| "FTP stalled")?
                            .map_err(|_| "FTP read failed")?;
                        if n == 0 {
                            break;
                        }
                        out.write_all(&chunk[..n])
                            .await
                            .map_err(|_| "Local write failed")?;
                        hash.update(&chunk[..n]);
                        self.progress(n);
                        record
                            .checkpoint(&slot, self.progress.bytes - start, &hash)
                            .await?;
                    }
                    timeout(WAIT, input.finish())
                        .await
                        .map_err(|_| "FTP timeout")?
                        .map_err(|_| "FTP did not confirm download")?;
                }
                Session::Ssh(s) => {
                    let attrs = s
                        .files
                        .lstat(row.path.as_str().to_owned())
                        .await
                        .map_err(|_| "Cannot verify SFTP source")?
                        .attrs;
                    if !attrs.file_type().is_file() {
                        return Err("Source changed or is a link".into());
                    }
                    let h = s
                        .files
                        .open(
                            row.path.as_str().to_owned(),
                            OpenFlags::READ,
                            FileAttributes::empty(),
                        )
                        .await
                        .map_err(|_| "Cannot open SFTP file")?
                        .handle;
                    loop {
                        let Session::Ssh(s) = &self.session else {
                            unreachable!()
                        };
                        let data = match s
                            .files
                            .read(h.clone(), self.progress.bytes - start, 32768)
                            .await
                        {
                            Ok(d) if !d.data.is_empty() => d.data,
                            Err(e) if eof(&e) => break,
                            _ => return Err("SFTP read failed".into()),
                        };
                        out.write_all(&data)
                            .await
                            .map_err(|_| "Local write failed")?;
                        hash.update(&data);
                        self.progress(data.len());
                        record
                            .checkpoint(&slot, self.progress.bytes - start, &hash)
                            .await?;
                    }
                    if let Session::Ssh(s) = &self.session {
                        s.files.close(h).await.map_err(|_| "SFTP close failed")?;
                    }
                }
            }
            if row.bytes.is_some_and(|n| n != self.progress.bytes - start) {
                if offset > 0 {
                    return Err(record.reject(&slot).await);
                }
                return Err("Download size mismatch".into());
            }
            out.sync_all().await.map_err(|_| "Cannot flush download")?;
            drop(out);
            if offset > 0 {
                let now = self
                    .session
                    .list(&row.path.parent().ok_or("Invalid file")?)
                    .await?
                    .into_iter()
                    .find(|e| e.path == row.path);
                if now.as_ref() != Some(&row) {
                    return Err(record.reject(&slot).await);
                }
            }
            self.progress.status = "Publishing";
            tokio::task::spawn_blocking(move || {
                tempfile::TempPath::try_from_path(temp)
                    .map_err(|_| ())?
                    .persist_noclobber(dst)
                    .map_err(|_| ())
            })
            .await
            .map_err(|_| "Publish failed")?
            .map_err(|_| "Destination changed or unavailable")?;
            slot.clear().await;
        }
        self.progress.finished += 1;
        Ok(())
    }

    async fn upload(&mut self, path: PathBuf, parent: &RemotePath, depth: usize) -> Result<()> {
        self.count(depth)?;
        if !path.is_absolute()
            || crate::vault::is_private_path(&path)
            || crate::vault::live::is_private(&path)
        {
            return Err("Private or virtual sources cannot be uploaded".into());
        }
        let _parents = guarded(&path).await?;
        let meta = fs::symlink_metadata(&path)
            .await
            .map_err(|_| "Cannot inspect source")?;
        safety::ordinary(&meta).map_err(|_| "Links and reparse points cannot be uploaded")?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Unsupported local filename")?;
        self.current(name, "Uploading");
        let Some((dst, old)) = self.target(&parent.child(name)?, meta.is_file()).await? else {
            self.progress.total = self.progress.total.map(|n| n.saturating_sub(meta.len()));
            return Ok(());
        };
        if meta.is_dir() {
            self.session.mkdir(&dst).await?;
            self.progress.recursive = true;
            let mut files = fs::read_dir(path).await.map_err(|_| "Cannot open folder")?;
            while let Some(child) = files
                .next_entry()
                .await
                .map_err(|_| "Cannot read directory")?
            {
                self.progress.items = self.progress.items.map(|n| n + 1);
                Box::pin(self.upload(child.path(), &dst, depth + 1)).await?;
            }
        } else {
            let mut opts = fs::OpenOptions::new();
            opts.read(true);
            #[cfg(windows)]
            opts.share_mode(1).custom_flags(0x00200000);
            let mut input = opts.open(&path).await.map_err(|_| "Cannot open source")?;
            let opened = input
                .metadata()
                .await
                .map_err(|_| "Cannot inspect source")?;
            safety::ordinary(&opened).map_err(|_| "Source changed")?;
            if opened.len() != meta.len()
                || opened.modified().ok() != meta.modified().ok()
                || opened.created().ok() != meta.created().ok()
            {
                return Err("Source changed before upload".into());
            }
            let meta = opened;
            self.check_publication(parent).await?;
            let slot = Slot::open(&self.profile, &path, &dst, true).await?;
            let (temp, mut record, offset, mut hash) =
                self.staged_upload(&slot, parent, &mut input, &meta).await?;
            let start = self.progress.bytes;
            self.progress.status = "Uploading";
            self.credit(offset);
            let mut buf = vec![0; 32768];
            match &mut self.session {
                Session::Ftp(f) => {
                    if offset > 0 {
                        f.resume_transfer(usize::try_from(offset).map_err(|_| "Offset too large")?)
                            .await
                            .map_err(|_| "Cannot set FTP offset")?;
                    }
                    let mut out = match timeout(WAIT, f.put_with_stream(temp.as_str())).await {
                        Ok(Ok(stream)) => stream,
                        _ if offset > 0 => return Err(record.reject(&slot).await),
                        _ => return Err("Cannot open FTP staging file".into()),
                    };
                    loop {
                        let n = input
                            .read(&mut buf)
                            .await
                            .map_err(|_| "Local read failed")?;
                        if n == 0 {
                            break;
                        }
                        if offset > 0 {
                            hash.update(&buf[..n]);
                        }
                        timeout(WAIT, out.write_all(&buf[..n]))
                            .await
                            .map_err(|_| "FTP upload stalled")?
                            .map_err(|_| "FTP upload failed")?;
                        self.progress(n);
                    }
                    timeout(WAIT, out.finish())
                        .await
                        .map_err(|_| "FTP upload timeout")?
                        .map_err(|_| "FTP upload not confirmed")?;
                }
                Session::Ssh(s) => {
                    let h = s
                        .files
                        .open(
                            temp.as_str().to_owned(),
                            if offset > 0 {
                                OpenFlags::WRITE
                            } else {
                                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE
                            },
                            FileAttributes::empty(),
                        )
                        .await
                        .map_err(|_| "Cannot create SFTP staging file")?
                        .handle;
                    loop {
                        let n = input
                            .read(&mut buf)
                            .await
                            .map_err(|_| "Local read failed")?;
                        if n == 0 {
                            break;
                        }
                        if offset > 0 {
                            hash.update(&buf[..n]);
                        }
                        let Session::Ssh(s) = &self.session else {
                            unreachable!()
                        };
                        s.files
                            .write(h.clone(), self.progress.bytes - start, buf[..n].to_vec())
                            .await
                            .map_err(|_| "SFTP upload failed")?;
                        self.progress(n);
                    }
                    if let Session::Ssh(s) = &self.session {
                        s.files.close(h).await.map_err(|_| "SFTP close failed")?;
                    }
                }
            }
            if self.progress.bytes - start != meta.len()
                || input
                    .metadata()
                    .await
                    .map_err(|_| "Cannot recheck source")?
                    .modified()
                    .ok()
                    != meta.modified().ok()
            {
                return Err("Upload size or source modification time changed".into());
            }
            if offset > 0 {
                self.progress.status = "Verifying";
                let _ = self.events.try_send(Event::Progress(self.progress.clone()));
                if self.session.remote_hash(&temp, meta.len()).await?
                    != <[u8; 32]>::from(hash.finalize())
                {
                    return Err(record.reject(&slot).await);
                }
            }
            self.progress.status = "Publishing";
            self.publish(&temp, &dst, old).await?;
            slot.clear().await;
        }
        self.progress.finished += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_names_and_conflicts() {
        for name in [
            "..",
            "NUL.txt",
            "com1",
            "lpt².jpg",
            "a:b",
            "a.",
            "aux .zip",
            "x?",
            "a\\b",
        ] {
            assert!(local_name(name).is_err(), "{name}");
        }
        assert!(local_name("notes.版本.txt").is_ok());
        assert_eq!(alternate("Report.TXT", 2), "Report (2).TXT");
        assert_eq!(alternate(".profile", 3), ".profile (3)");
    }
    #[tokio::test]
    async fn cancellation_before_open() {
        let access = Access {
            profile: Profile {
                id: new_id(),
                name: "test".into(),
                host: String::new(),
                port: 22,
                user: "test".into(),
                protocol: Protocol::Sftp,
                initial: RemotePath::parse("/").unwrap(),
                key_file: None,
                remember: false,
                ftp_no_replace: false,
            },
            secret: None,
        };
        let stop = TransferControl::default();
        stop.cancel();
        let (tx, _rx) = flume::bounded(1);
        let result = access.run(Operation::Delete(vec![], false), tx, stop).await;
        assert!(matches!(result, Err(Failure::Message("Cancelled"))));
    }
}
