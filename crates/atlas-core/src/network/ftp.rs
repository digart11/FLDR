use super::*;
use rustls_platform_verifier::BuilderVerifierExt;
use suppaftp::{tokio::AsyncRustlsConnector, Status};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpStream,
};

fn tls(_p: &Profile) -> Result<AsyncRustlsConnector> {
    #[cfg(test)]
    if let Some(dir) = super::loopback::isolated(&_p.id) {
        let mut store = rustls::RootCertStore::empty();
        store
            .add(std::fs::read(dir.join("cert.der")).unwrap().into())
            .unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(store)
        .with_no_client_auth();
        return Ok(AsyncRustlsConnector::from(
            tokio_rustls::TlsConnector::from(Arc::new(config)),
        ));
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| "TLS configuration failed")?
    .with_platform_verifier()
    .map_err(|_| "TLS verifier unavailable")?
    .with_no_client_auth();
    Ok(AsyncRustlsConnector::from(
        tokio_rustls::TlsConnector::from(Arc::new(config)),
    ))
}

pub(super) async fn open(p: &Profile, secret: &str) -> Result<Ftp> {
    if secret.chars().any(char::is_control) {
        return Err("Invalid FTP credential characters".into());
    }
    let socket = TcpStream::connect((p.host.as_str(), p.port))
        .await
        .map_err(|_| "FTP connection failed")?;
    let peer = socket
        .peer_addr()
        .map_err(|_| "Cannot identify FTP peer")?
        .ip();
    let mut client = if p.protocol == Protocol::Implicit {
        #[allow(deprecated)]
        Ftp::connect_secure_implicit_with_stream(socket, tls(p)?, &p.host)
            .await
            .map_err(|_| "Implicit FTPS connection or certificate verification failed")?
    } else {
        let raw = Ftp::connect_with_stream(socket)
            .await
            .map_err(|_| "FTP greeting failed")?;
        if p.protocol == Protocol::Explicit {
            raw.into_secure(tls(p)?, &p.host)
                .await
                .map_err(|_| "Explicit FTPS negotiation or certificate verification failed")?
        } else {
            raw
        }
    };
    client.set_passive_nat_workaround(true);
    client = client.passive_stream_builder(move |addr| {
        Box::pin(async move {
            if addr.port() < 1024 {
                return Err(suppaftp::FtpError::ConnectionError(
                    std::io::ErrorKind::PermissionDenied.into(),
                ));
            }
            TcpStream::connect((peer, addr.port()))
                .await
                .map_err(suppaftp::FtpError::ConnectionError)
        })
    });
    client
        .login(p.user.as_str(), secret)
        .await
        .map_err(|_| "FTP authentication failed")?;
    if p.protocol == Protocol::Implicit {
        for cmd in ["PBSZ 0", "PROT P"] {
            client
                .custom_command(cmd, &[Status::CommandOk])
                .await
                .map_err(|_| "FTPS data protection was refused")?;
        }
    }
    client
        .transfer_type(suppaftp::types::FileType::Binary)
        .await
        .map_err(|_| "FTP binary mode unavailable")?;
    Ok(client)
}

fn mlsd(dir: &RemotePath, line: &str) -> Result<Option<Entry>> {
    let (facts, name) = line.split_once(' ').ok_or("Invalid MLSD response")?;
    let mut kind = None;
    let mut bytes = None;
    let mut modified = None;
    for fact in facts.split(';') {
        let Some((key, value)) = fact.split_once('=') else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "type" => kind = Some(value.to_ascii_lowercase()),
            "size" => bytes = value.parse().ok(),
            "modify" => {
                modified = value
                    .get(..14)
                    .and_then(|v| chrono::NaiveDateTime::parse_from_str(v, "%Y%m%d%H%M%S").ok())
                    .map(|t| t.and_utc().timestamp())
            }
            _ => {}
        }
    }
    let kind = kind.as_deref().ok_or("Missing MLSD type")?;
    if matches!(kind, "cdir" | "pdir") || matches!(name, "." | "..") {
        return Ok(None);
    }
    Ok(Some(Entry {
        path: dir.child(name)?,
        directory: kind == "dir",
        link: !matches!(kind, "dir" | "file"),
        bytes: if kind == "file" { bytes } else { None },
        modified,
    }))
}

pub(super) async fn list(client: &mut Ftp, dir: &RemotePath) -> Result<Vec<Entry>> {
    client
        .cwd(dir.as_str())
        .await
        .map_err(|_| "Cannot open FTP directory")?;
    let (_, stream) = client
        .custom_data_command("MLSD", &[Status::AboutToSend, Status::AlreadyOpen])
        .await
        .map_err(|_| "FTP listing failed. This server must support MLSD.")?;
    let mut input = BufReader::new(stream);
    let mut rows = Vec::new();
    let mut line = Vec::new();
    let mut total = 0;
    loop {
        line.clear();
        let n = (&mut input)
            .take(16384)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| "FTP listing interrupted")?;
        if n == 0 {
            break;
        }
        total += n;
        if n >= 16384 || total > 32 * 1024 * 1024 || rows.len() >= LIMIT {
            return Err("FTP listing too large".into());
        }
        let raw = std::str::from_utf8(&line).map_err(|_| "Unsupported non-UTF-8 FTP filename")?;
        let raw = raw.strip_suffix('\n').ok_or("Incomplete FTP response")?;
        if let Some(row) = mlsd(dir, raw.strip_suffix('\r').unwrap_or(raw))? {
            rows.push(row);
        }
    }
    input
        .into_inner()
        .finish()
        .await
        .map_err(|_| "FTP listing not confirmed")?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_mlsd_name() {
        let dir = RemotePath::parse("/").unwrap();
        let row = mlsd(&dir, "type=file;modify=20250101000000;  A ")
            .unwrap()
            .unwrap();
        assert_eq!(row.path.name(), " A ");
        assert_eq!(row.bytes, None);
        assert!(row.modified.is_some());
        assert!(mlsd(&dir, "type=file; ../x").is_err());
    }
}

// A negative check, never a substitute for an administrator-enforced policy.
// Only address fresh, disposable probe files. Abort on ambiguous replies.
pub(super) async fn verify_rename(client: &mut Ftp, parent: &RemotePath) -> Result<()> {
    let prefix = format!(".fldr-{}", uuid::Uuid::new_v4());
    let a = parent.child(&format!("{prefix}-a.part"))?;
    let b = parent.child(&format!("{prefix}-b.part"))?;
    timeout(WAIT, async {
        for p in [&a, &b] {
            let out = client
                .put_with_stream(p.as_str())
                .await
                .map_err(|_| Failure::Unknown)?;
            out.finish().await.map_err(|_| Failure::Unknown)?;
        }
        client
            .custom_command(
                format!("RNFR {}", a.as_str()),
                &[Status::RequestFilePending],
            )
            .await
            .map_err(|_| Failure::Unknown)?;
        let refused = match client
            .custom_command(
                format!("RNTO {}", b.as_str()),
                &[Status::RequestedFileActionOk, Status::CommandOk],
            )
            .await
        {
            Ok(_) => false,
            Err(suppaftp::FtpError::UnexpectedResponse(r))
                if r.status == Status::FileUnavailable =>
            {
                true
            }
            _ => return Err(Failure::Unknown),
        };
        if refused {
            client.rm(a.as_str()).await.map_err(|_| Failure::Unknown)?;
        }
        client.rm(b.as_str()).await.map_err(|_| Failure::Unknown)?;
        if !refused {
            return Err("Server permits FTP overwrite. Upload and rename blocked.".into());
        }
        Ok(())
    })
    .await
    .map_err(|_| Failure::Unknown)?
}

#[cfg(test)]
#[tokio::test]
async fn loopback_listing_uses_control_peer() {
    use tokio::net::TcpListener;
    let ctrl = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = ctrl.local_addr().unwrap().port();
    let server = async move {
        let data = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let d = data.local_addr().unwrap().port();
        let (mut socket, _) = ctrl.accept().await.unwrap();
        let (input, mut output) = socket.split();
        let mut lines = BufReader::new(input).lines();
        output.write_all(b"220 ready\r\n").await.unwrap();
        for (cmd, response) in [
            ("USER test", "331 login required"),
            ("PASS test", "230 accepted"),
            ("TYPE I", "200 binary"),
            ("CWD /", "250 ok"),
            (
                "PASV",
                &format!(
                    "227 Entering Passive Mode (127,0,0,2,{},{})",
                    d / 256,
                    d % 256
                ),
            ),
            ("MLSD", "150 sending"),
        ] {
            assert_eq!(lines.next_line().await.unwrap().as_deref(), Some(cmd));
            output
                .write_all(format!("{response}\r\n").as_bytes())
                .await
                .unwrap();
        }
        let (mut stream, _) = data.accept().await.unwrap();
        stream
            .write_all(b"type=file;size=12; A.txt\r\ntype=file; a.txt\r\n")
            .await
            .unwrap();
        drop(stream);
        output.write_all(b"226 done\r\n").await.unwrap();
    };
    let root = RemotePath::parse("/").unwrap();
    let access = Access {
        profile: Profile {
            id: new_id(),
            name: "test".into(),
            host: "127.0.0.1".into(),
            port,
            user: "test".into(),
            protocol: Protocol::Ftp,
            initial: root.clone(),
            key_file: None,
            remember: false,
            ftp_no_replace: false,
        },
        secret: Some(Arc::new(Zeroizing::new("test".to_owned()))),
    };
    let (_, rows) = timeout(Duration::from_secs(5), async {
        tokio::join!(server, access.list(root))
    })
    .await
    .unwrap();
    let rows = rows.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].bytes, Some(12));
    assert_eq!(rows[1].bytes, None);
    assert_ne!(rows[0].path, rows[1].path);
}
