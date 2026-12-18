//! Set FLDR_TEST_PYTHON to an interpreter with pyftpdlib, pyOpenSSL and asyncssh.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Instant,
};

pub(super) fn isolated(id: &ConnectionId) -> Option<PathBuf> {
    let key = id.0.strip_prefix("test-")?;
    let uuid = uuid::Uuid::parse_str(key).ok()?;
    Some(std::env::temp_dir().join(format!("fldr-test-{uuid}")))
}
struct Server(Child, PathBuf);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

async fn transfer(
    a: &Access,
    op: Operation,
    interrupt: bool,
    answer: Conflict,
) -> Result<(Progress, usize)> {
    let (tx, rx) = flume::bounded(4);
    let stop = TransferControl::default();
    let run = a.run(op, tx, stop.clone());
    let start = Instant::now();
    let mut n = 0;
    let mut resumed = false;
    let mut last = 0;
    let drain = async {
        while let Ok(event) = rx.recv_async().await {
            match event {
                Event::Progress(p) => {
                    assert!(p.bytes >= last);
                    last = p.bytes;
                    n += 1;
                    if interrupt && p.bytes > 0 {
                        tokio::time::sleep(Duration::from_millis(6)).await;
                        stop.cancel();
                    }
                }
                Event::Conflict(_, _, tx) => {
                    let _ = tx.send(Conflict::Keep);
                }
                Event::Resume(_, valid, tx) => {
                    if answer == Conflict::Resume {
                        assert!(valid, "resume unavailable");
                        resumed = true;
                    }
                    if answer == Conflict::Restart {
                        assert!(!valid, "invalid partial was offered for resume");
                    }
                    let _ = tx.send(answer);
                }
            }
        }
    };
    let (result, _) = tokio::join!(run, drain);
    eprintln!(
        "{:?} elapsed={:?} events={n} bytes={} resumed={resumed} outcome={:?}",
        a.profile.protocol,
        start.elapsed(),
        result.as_ref().map_or(last, |p| p.bytes),
        result.as_ref().err()
    );
    if !interrupt && answer == Conflict::Resume {
        assert!(resumed);
    }
    result.map(|p| (p, n))
}

async fn exercise(protocol: Protocol) {
    let id = ConnectionId(format!("test-{}", uuid::Uuid::new_v4()));
    let base = isolated(&id).unwrap();
    std::fs::create_dir(&base).unwrap();
    let remote = base.join("remote");
    let local = base.join("local");
    std::fs::create_dir(&remote).unwrap();
    std::fs::create_dir(&local).unwrap();
    let secret = uuid::Uuid::new_v4().to_string();
    let mut cmd = Command::new(std::env::var_os("FLDR_TEST_PYTHON").unwrap());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut server = Server(
        cmd.args(["-c", include_str!("loopback.py"), &format!("{protocol:?}")])
            .current_dir(&base)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
        base.clone(),
    );
    writeln!(server.0.stdin.take().unwrap(), "{secret}").unwrap();
    let mut line = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let root = RemotePath::parse("/").unwrap();
    let a = Access {
        profile: Profile {
            id,
            name: "fixture".into(),
            host: "127.0.0.1".into(),
            port: line.trim().parse().unwrap(),
            protocol,
            user: "fixture".into(),
            initial: root.clone(),
            key_file: None,
            remember: false,
            ftp_no_replace: false,
        },
        secret: Some(Arc::new(Zeroizing::new(secret))),
    };
    if protocol == Protocol::Sftp {
        let Err(Failure::Trust(fp)) = a.list(root.clone()).await else {
            panic!("Expected first-use fingerprint")
        };
        trust(a.profile.clone(), fp).await.unwrap();
    }
    let src = base.join("large.bin");
    let mut f = std::fs::File::create(&src).unwrap();
    let mut digest = Sha256::new();
    for i in 0..256u16 {
        let block = vec![i as u8; 65536];
        digest.update(&block);
        f.write_all(&block).unwrap();
    }
    drop(f);
    let expected = digest.finalize();
    let up = Operation::Upload(vec![src.clone()], root.clone());
    assert!(transfer(&a, up.clone(), true, Conflict::Cancel)
        .await
        .is_err());
    assert!(!remote.join("large.bin").exists());
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (p, _) = transfer(&a, up, false, Conflict::Resume).await.unwrap();
    assert_eq!(p.finished, 1);
    assert_eq!(
        Sha256::digest(std::fs::read(remote.join("large.bin")).unwrap()),
        expected
    );
    let files = a.list(root.clone()).await.unwrap();
    let row = files
        .into_iter()
        .find(|e| e.path.name() == "large.bin")
        .unwrap();
    let down = Operation::Download(vec![row], local.clone());
    assert!(transfer(&a, down.clone(), true, Conflict::Cancel)
        .await
        .is_err());
    assert!(!local.join("large.bin").exists());
    let (p, _) = transfer(&a, down.clone(), false, Conflict::Resume)
        .await
        .unwrap();
    assert_eq!(p.finished, 1);
    assert_eq!(
        Sha256::digest(std::fs::read(local.join("large.bin")).unwrap()),
        expected
    );
    if protocol == Protocol::Ftp {
        let second = base.join("interrupt.bin");
        std::fs::copy(&src, &second).unwrap();
        let interrupted = Operation::Upload(vec![second], root.clone());
        std::fs::write(base.join("drop_up"), b"").unwrap();
        assert!(transfer(&a, interrupted.clone(), false, Conflict::Cancel)
            .await
            .is_err());
        std::fs::remove_file(base.join("drop_up")).unwrap();
        assert!(!remote.join("interrupt.bin").exists());
        transfer(&a, interrupted, false, Conflict::Resume)
            .await
            .unwrap();
        assert_eq!(
            Sha256::digest(std::fs::read(remote.join("interrupt.bin")).unwrap()),
            expected
        );
        for mode in ["slow", "refuse", "tamper"] {
            let dir = base.join(mode.to_owned() + "-out");
            std::fs::create_dir(&dir).unwrap();
            let Operation::Download(rows, _) = down.clone() else {
                unreachable!()
            };
            let op = Operation::Download(rows, dir.clone());
            std::fs::write(base.join("drop"), b"").unwrap();
            assert!(transfer(&a, op.clone(), false, Conflict::Cancel)
                .await
                .is_err());
            std::fs::remove_file(base.join("drop")).unwrap();
            assert!(!dir.join("large.bin").exists());
            if mode == "slow" {
                std::fs::write(base.join("slow"), b"").unwrap();
                let (_, events) = transfer(&a, op, false, Conflict::Resume).await.unwrap();
                assert!(events > 3 && events < 30);
                std::fs::remove_file(base.join("slow")).unwrap();
            } else {
                if mode == "refuse" {
                    std::fs::write(base.join("refuse"), b"").unwrap();
                    assert!(transfer(&a, op.clone(), false, Conflict::Resume)
                        .await
                        .is_err());
                    std::fs::remove_file(base.join("refuse")).unwrap();
                } else {
                    let partial = std::fs::read_dir(&dir)
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(partial)
                        .unwrap()
                        .write_all(b"changed")
                        .unwrap();
                }
                transfer(&a, op, false, Conflict::Restart).await.unwrap();
            }
            assert_eq!(
                Sha256::digest(std::fs::read(dir.join("large.bin")).unwrap()),
                expected
            );
        }
    }
    let tree = base.join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("nested.txt"), b"nested").unwrap();
    let small = base.join("small.txt");
    std::fs::write(&small, b"small").unwrap();
    let multi = Operation::Upload(vec![tree, small], root.clone());
    transfer(&a, multi.clone(), false, Conflict::Cancel)
        .await
        .unwrap();
    transfer(&a, multi, false, Conflict::Cancel).await.unwrap();
    assert_eq!(
        std::fs::read(remote.join("tree (2)/nested.txt")).unwrap(),
        b"nested"
    );
    assert_eq!(
        std::fs::read(remote.join("small (2).txt")).unwrap(),
        b"small"
    );
}
#[tokio::test]
#[ignore = "Requires isolated Python fixture"]
async fn ftp_roundtrip() {
    exercise(Protocol::Ftp).await
}
#[tokio::test]
#[ignore = "Requires isolated Python fixture"]
async fn ftps_roundtrip() {
    exercise(Protocol::Explicit).await
}
#[tokio::test]
#[ignore = "Requires isolated Python fixture"]
async fn sftp_roundtrip() {
    exercise(Protocol::Sftp).await
}
