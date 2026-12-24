#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectStamp {
    pub identity: (u64, u64),
    pub size: u64,
    pub modified: std::time::SystemTime,
    pub digest: [u8; 32],
}
#[derive(Debug, Clone)]
pub struct TransferUndo {
    pub source: std::path::PathBuf,
    pub destination: std::path::PathBuf,
    pub stamp: ObjectStamp,
}

use std::collections::VecDeque;
use std::path::PathBuf;

#[cfg(windows)]
pub struct RecycledItem {
    pub original: PathBuf,
    pub payload: PathBuf,
    pub metadata: PathBuf,
    pub payload_id: (u32, u32, u32),
    pub metadata_id: (u32, u32, u32),
    pub size: u64,
    pub ticks: u64,
}

pub enum UndoEntry {
    #[cfg(windows)]
    Recycled(Vec<RecycledItem>),
    VerifiedTransfer { kind: crate::ops::TransferKind, items: Vec<TransferUndo> },
    /// Exact (source, destination) pairs as executed — survives conflict
    /// renames, where the destination name differs from the source name.
    Move {
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    /// Exact (source, destination) pairs of a copy; undo trashes the
    /// destinations, redo copies again.
    Copy {
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    /// Trashed paths sent to recycle bin; undo restores them back to original location.
    Trash {
        paths: Vec<PathBuf>,
    },
}

#[derive(Default)]
pub struct UndoStack {
    pub undo: VecDeque<UndoEntry>,
    pub redo: VecDeque<UndoEntry>,
}

impl UndoStack {
    pub fn push(&mut self, entry: UndoEntry) {
        self.redo.clear();
        self.undo.push_back(entry);
        if self.undo.len() > 50 {
            self.undo.pop_front();
        }
    }
}
