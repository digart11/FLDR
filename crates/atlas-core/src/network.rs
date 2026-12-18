//! Native network sessions. Independent of the optional cloud extension.
use atlas_model::network::{ConnectionId, Entry, Profile, Protocol, RemotePath};
use russh_sftp::{
    client::{error::Error as SftpError, RawSftpSession},
    protocol::{FileAttributes, OpenFlags, StatusCode},
};
use std::{sync::Arc, time::Duration};
use suppaftp::tokio::AsyncRustlsFtpStream as Ftp;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
use zeroize::Zeroizing;

#[cfg(test)]
mod loopback;
mod credentials;
mod ftp;
mod jobs;
mod journal;
mod ssh;
pub use credentials::{forget, save_secret, trust};
pub use jobs::*;
pub use journal::pending;

pub type Secret = Arc<Zeroizing<String>>;
#[derive(Clone)]
pub struct Access {
    pub profile: Profile,
    pub secret: Option<Secret>,
}

#[derive(Debug)]
pub enum Failure {
    Message(&'static str),
    Trust(String),
    Unknown,
}
impl Failure {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Message(text) => text,
            Self::Trust(_) => "Verify SSH host key",
            Self::Unknown => {
                "Server outcome unknown. Refresh before attempting the operation again."
            }
        }
    }
}
impl From<&'static str> for Failure {
    fn from(text: &'static str) -> Self {
        Self::Message(text)
    }
}
type Result<T> = std::result::Result<T, Failure>;
const LIMIT: usize = 50_000;
const WAIT: Duration = Duration::from_secs(30);
static CONNECT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static LIST: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);
static JOBS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

pub fn new_id() -> ConnectionId {
    ConnectionId(uuid::Uuid::new_v4().to_string())
}

enum Session {
    Ftp(Box<Ftp>),
    Ssh(ssh::Session),
}

impl Access {
    async fn open(&self) -> Result<Session> {
        self.profile.validate()?;
        let _permit = CONNECT
            .acquire()
            .await
            .map_err(|_| "Connection cancelled")?;
        let secret = match self.secret.clone() {
            Some(s) => s,
            None => credentials::load(self.profile.clone()).await?,
        };
        timeout(WAIT, async {
            match self.profile.protocol {
                Protocol::Sftp => ssh::open(&self.profile, secret).await.map(Session::Ssh),
                _ => ftp::open(&self.profile, &secret)
                    .await
                    .map(|s| Session::Ftp(Box::new(s))),
            }
        })
        .await
        .map_err(|_| "Connection or authentication timed out")?
    }

    pub async fn list(&self, path: RemotePath) -> Result<Vec<Entry>> {
        let _permit = LIST.acquire().await.map_err(|_| "Listing cancelled")?;
        self.open().await?.list(&path).await
    }
}

fn eof(e: &SftpError) -> bool {
    matches!(e, SftpError::Status(s) if s.status_code == StatusCode::Eof)
}

impl Session {
    async fn list(&mut self, path: &RemotePath) -> Result<Vec<Entry>> {
        timeout(WAIT, async {
            match self {
                Self::Ftp(f) => ftp::list(f, path).await,
                Self::Ssh(s) => ssh::list(&s.files, path).await,
            }
        })
        .await
        .map_err(|_| "Directory listing timed out")?
    }

    async fn mkdir(&mut self, p: &RemotePath) -> Result<()> {
        let name = p.as_str();
        timeout(WAIT, async {
            match self {
                Self::Ftp(f) => f.mkdir(name).await.map_err(|_| Failure::Unknown),
                Self::Ssh(s) => s
                    .files
                    .mkdir(name.to_owned(), FileAttributes::empty())
                    .await
                    .map(|_| ())
                    .map_err(|_| Failure::Unknown),
            }
        })
        .await
        .map_err(|_| Failure::Unknown)?
    }

    async fn remove(&mut self, p: &RemotePath, dir: bool) -> Result<()> {
        let n = p.as_str();
        timeout(WAIT, async {
            match self {
                Self::Ftp(f) => if dir {
                    f.cwd("/").await.map_err(|_| "Cannot leave FTP directory")?;
                    f.rmdir(n).await
                } else {
                    f.rm(n).await
                }
                .map_err(|_| Failure::Unknown),
                Self::Ssh(s) => if dir {
                    s.files.rmdir(n.to_owned()).await
                } else {
                    s.files.remove(n.to_owned()).await
                }
                .map(|_| ())
                .map_err(|_| Failure::Unknown),
            }
        })
        .await
        .map_err(|_| Failure::Unknown)?
    }

    async fn rename(&mut self, src: &RemotePath, dst: &RemotePath, replace: bool) -> Result<()> {
        let (from, to) = (src.as_str(), dst.as_str());
        timeout(WAIT, async {
            match self {
                Self::Ftp(f) => f.rename(from, to).await.map_err(|_| Failure::Unknown),
                Self::Ssh(s) => if replace {
                    s.files.posix_rename(from.to_owned(), to.to_owned()).await
                } else {
                    s.files.rename(from.to_owned(), to.to_owned()).await
                }
                .map(|_| ())
                .map_err(|_| Failure::Unknown),
            }
        })
        .await
        .map_err(|_| Failure::Unknown)?
    }
}
