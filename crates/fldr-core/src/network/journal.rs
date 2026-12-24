//! Local TransferPair records contain filesystem paths and may be resumed.
//! Remote work instead gets an intent marker with no credentials or paths.
//! A surviving marker is evidence of uncertainty, never permission to replay.
use super::*;
use crate::util::config;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub(super) fn directory(id: &ConnectionId) -> PathBuf {
    #[cfg(test)]
    if let Some(dir)=super::loopback::isolated(id){return dir.join("journal");}
    config::data_dir()
        .join("network-transfers")
        .join(format!("{:x}", Sha256::digest(id.0.as_bytes())))
}

pub(super) async fn begin(id: ConnectionId, op: &Operation) -> Result<PathBuf> {
    let kind = match op {
        Operation::Upload(..) => "upload",
        Operation::Download(..) => "download",
        Operation::Move(..) => "move",
        Operation::Delete(..) => "delete",
        Operation::Create(..) => "mkdir",
        Operation::Rename(..) => "rename",
    };
    tokio::task::spawn_blocking(move || {
        let path = directory(&id).join(format!("{kind}-{}.pending", uuid::Uuid::new_v4()));
        config::write_atomic(
            &path,
            b"Outcome unknown. Inspect both endpoints before retrying.",
        )
        .map_err(|_| "Could not journal transfer")?;
        Ok(path)
    })
    .await
    .map_err(|_| "Journal unavailable")?
}

pub async fn pending(id: ConnectionId) -> bool {
    tokio::task::spawn_blocking(move || {
        std::fs::read_dir(directory(&id)).is_ok_and(|mut entries| {
            entries.any(|e| e.is_ok_and(|e| e.path().extension().is_some_and(|s| s == "pending" || s == "resume")))
        })
    })
    .await
    .unwrap_or(false)
}
