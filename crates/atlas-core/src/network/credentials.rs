use super::*;
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

fn record(p: &Profile, host_key: bool) -> (PathBuf, Vec<u8>) {
    let scope = if host_key {
        format!("ssh:{}:{}", p.host.to_ascii_lowercase(), p.port)
    } else {
        format!(
            "login:{}:{:?}:{}:{}:{}:{:?}",
            p.id.0, p.protocol, p.host, p.port, p.user, p.key_file
        )
    };
    let path = crate::util::config::config_dir()
        .join("network")
        .join(format!("{:x}.bin", Sha256::digest(scope.as_bytes())));
    #[cfg(test)]
    let path=super::loopback::isolated(&p.id).map_or_else(||path.clone(),|dir|dir.join(path.file_name().unwrap()));
    (path, scope.into_bytes())
}

#[cfg(windows)]
fn seal(bytes: &[u8], context: &[u8]) -> Result<Vec<u8>> {
    atlas_win_space::data_protection::protect(bytes, context)
        .map_err(|_| "Windows could not protect credentials".into())
}
#[cfg(windows)]
fn unseal(bytes: &[u8], context: &[u8]) -> Result<Vec<u8>> {
    atlas_win_space::data_protection::unprotect(bytes, context)
        .map_err(|_| "Cannot unlock saved network credentials".into())
}
#[cfg(not(windows))]
fn seal(_: &[u8], _: &[u8]) -> Result<Vec<u8>> {
    Err("Windows DPAPI required".into())
}
#[cfg(not(windows))]
fn unseal(_: &[u8], _: &[u8]) -> Result<Vec<u8>> {
    Err("Windows DPAPI required".into())
}

pub async fn save_secret(profile: Profile, secret: Secret) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let (path, context) = record(&profile, false);
        let blob = seal(secret.as_bytes(), &context)?;
        crate::util::config::write_atomic(&path, &blob)
            .map_err(|_| "Could not save credentials".into())
    })
    .await
    .map_err(|_| "Credential worker stopped")?
}
pub async fn forget(profile: Profile) -> Result<()> {
    let file = record(&profile, false).0;
    match tokio::fs::remove_file(file).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err("Could not remove credentials".into()),
    }
}
pub(super) async fn load(profile: Profile) -> Result<Secret> {
    if !profile.remember {
        return Err("Enter credentials to connect".into());
    }
    tokio::task::spawn_blocking(move || {
        let (path, context) = record(&profile, false);
        let sealed =
            fs::read(path).map_err(|_| "Saved credentials unavailable. Edit connection.")?;
        let raw = unseal(&sealed, &context)?;
        let value = String::from_utf8(raw).map_err(|_| "Invalid credential data")?;
        Ok(Arc::new(Zeroizing::new(value)))
    })
    .await
    .map_err(|_| "Credential worker stopped")?
}

pub(super) async fn known(profile: Profile) -> Result<Option<String>> {
    tokio::task::spawn_blocking(move || {
        let (path, context) = record(&profile, true);
        match fs::read(path) {
            Ok(data) => Ok(Some(
                String::from_utf8(unseal(&data, &context)?)
                    .map_err(|_| "Invalid SSH trust record")?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err("Cannot read SSH trust record".into()),
        }
    })
    .await
    .map_err(|_| "SSH trust worker stopped")?
}

pub async fn trust(profile: Profile, fingerprint: String) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let (path, context) = record(&profile, true);
        let dir = path.parent().ok_or("Invalid trust directory")?;
        fs::create_dir_all(dir).map_err(|_| "Cannot create trust directory")?;
        let mut tmp =
            tempfile::NamedTempFile::new_in(dir).map_err(|_| "Cannot stage SSH trust record")?;
        tmp.write_all(&seal(fingerprint.as_bytes(), &context)?)
            .map_err(|_| "Cannot write trust record")?;
        tmp.persist_noclobber(path)
            .map_err(|_| "SSH trust record exists or cannot be saved")?;
        Ok(())
    })
    .await
    .map_err(|_| "SSH trust worker stopped")?
}


#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn credential_roundtrip() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let profile = Profile {
                id: new_id(),
                name: "Credential Test".into(),
                host: "localhost".into(),
                port: 21,
                user: "test-user".into(),
                protocol: Protocol::Explicit,
                initial: RemotePath::parse("/").unwrap(),
                key_file: None,
                remember: true,
                ftp_no_replace: false,
            };

            let (path, _) = record(&profile, false);

            for password in ["FLDR-Test-Only", "FLDR-Updated-Test"] {
                let secret = Arc::new(Zeroizing::new(password.into()));

                save_secret(profile.clone(), secret)
                    .await
                    .expect("Credential save failed");

                let encrypted = fs::read(&path).unwrap();

                assert!(!encrypted.windows(password.len())
                    .any(|w| w == password.as_bytes()));

                let restored = load(profile.clone())
                    .await
                    .expect("Credential load failed");

                assert_eq!(restored.as_str(), password);
            }

            forget(profile.clone()).await.unwrap();
            assert!(!path.exists());
            assert!(load(profile).await.is_err());
        });
    }
}
