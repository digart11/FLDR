//! Network names never enter std::path or Windows Shell APIs.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectionId(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Protocol {
    Ftp,
    Explicit,
    Implicit,
    Sftp,
}
impl Protocol {
    pub fn port(self) -> u16 {
        match self {
            Self::Sftp => 22,
            Self::Implicit => 990,
            _ => 21,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Ftp => "FTP",
            Self::Sftp => "SFTP",
            _ => "FTPS",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RemotePath(String);

impl TryFrom<String> for RemotePath {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl RemotePath {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        if value.len() > 4096 {
            return Err("Remote path is too long");
        }
        let mut names = Vec::new();
        for name in value.split('/') {
            match name {
                "" | "." => continue,
                ".." => {
                    names.pop().ok_or("Cannot ascend past the root")?;
                }
                _ => {
                    Self::validate(name)?;
                    names.push(name);
                }
            }
        }
        Ok(Self(format!("/{}", names.join("/"))))
    }
    pub fn validate(name: &str) -> Result<(), &'static str> {
        if name.is_empty()
            || name.len() > 1024
            || matches!(name, "." | "..")
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
        {
            return Err("Invalid or unsupported remote filename");
        }
        Ok(())
    }
    pub fn child(&self, name: &str) -> Result<Self, &'static str> {
        Self::validate(name)?;
        Self::parse(&format!("{}/{}", self.0.trim_end_matches('/'), name))
    }
    pub fn parent(&self) -> Option<Self> {
        if self.0 == "/" {
            return None;
        }
        Self::parse(self.0.rsplit_once('/')?.0).ok()
    }
    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or("")
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn below(&self, other: &Self) -> bool {
        self.0
            .strip_prefix(other.as_str())
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
            || other.0 == "/"
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub id: ConnectionId,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub protocol: Protocol,
    pub initial: RemotePath,
    pub key_file: Option<std::path::PathBuf>,
    pub remember: bool,
    #[serde(default)]
    pub ftp_no_replace: bool,
}
impl Profile {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.host.is_empty()
            || self.host.len() > 253
            || self.port == 0
            || !(self.host.parse::<std::net::IpAddr>().is_ok()
                || self
                    .host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')))
        {
            return Err("Enter a hostname or IP address and a valid port");
        }
        if self.user.is_empty()
            || self.user.chars().any(char::is_control)
            || self.name.is_empty()
            || self.name.chars().any(char::is_control)
        {
            return Err("Enter a valid username and display name");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: RemotePath,
    pub directory: bool,
    pub link: bool,
    pub bytes: Option<u64>,
    pub modified: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Local(std::path::PathBuf),
    Remote(ConnectionId, RemotePath),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity() {
        let a = RemotePath::parse("/A/./b/../C").unwrap();
        assert_eq!(a.as_str(), "/A/C");
        assert_ne!(a, RemotePath::parse("/a/c").unwrap());
        for n in ["", ".", "..", "a/b", "a\\b", "x\r\nDELE y", "x\0"] {
            assert!(a.child(n).is_err());
        }
        assert!(RemotePath::parse("/../x").is_err());
        assert_eq!(a.parent().unwrap().as_str(), "/A");
    }
    #[test]
    fn routing_and_serialization() {
        for (protocol, port) in [
            (Protocol::Ftp, 21),
            (Protocol::Explicit, 21),
            (Protocol::Implicit, 990),
            (Protocol::Sftp, 22),
        ] {
            assert_eq!(protocol.port(), port);
            let p = Profile {
                protocol,
                port,
                id: ConnectionId("id".into()),
                name: "test".into(),
                host: "host".into(),
                user: "me".into(),
                remember: true,
                initial: RemotePath::parse("/").unwrap(),
                key_file: None,
                ftp_no_replace: false,
            };
            let json = serde_json::to_string(&p).unwrap();
            assert!(!json.contains("password") && !json.contains("passphrase"));
            assert_eq!(serde_json::from_str::<Profile>(&json).unwrap(), p);
            assert!(crate::location::Location::Network(p.id, p.initial)
                .fs_dir()
                .is_none());
        }
    }
}

/// Both identities must match, including after a reconnect to the same path.
pub fn listing_current(pending: (u64, u64), received: (u64, u64)) -> bool {
    pending == received
}

#[test]
fn reject_stale_listings() {
    assert!(listing_current((3, 4), (3, 4)));
    assert!(!listing_current((3, 4), (2, 4)));
    assert!(!listing_current((3, 4), (3, 5)));
}
