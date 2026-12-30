//! Published generations share sorted directory blocks. The single writer
//! copies only blocks it changes. Keys are shared with the temporary parent
//! table during restore. No second resident path or file-name index is built.
use super::*;
use std::ops::{Index, RangeFrom};

type Row = (Arc<Path>, Directory);
type Block = Arc<Vec<Row>>;
const ROWS: usize = 128;
type Iter<'a> = Box<dyn Iterator<Item = (&'a Path, &'a Directory)> + 'a>;

#[derive(Clone)]
pub(super) enum Directories {
    Original(BTreeMap<PathBuf, Directory>),
    Blocks { blocks: Vec<Block>, len: usize },
}

impl Default for Directories {
    fn default() -> Self {
        Self::new(crate::fs::folder_size::rc2_enabled())
    }
}

fn block_at(blocks: &[Block], path: &Path) -> usize {
    blocks
        .partition_point(|b| b[0].0.as_ref() <= path)
        .saturating_sub(1)
}

fn position(rows: &[Row], path: &Path) -> Result<usize, usize> {
    rows.binary_search_by(|(key, _)| key.as_ref().cmp(path))
}

impl Directories {
    pub fn new(compact: bool) -> Self {
        if compact {
            Self::Blocks {
                blocks: vec![],
                len: 0,
            }
        } else {
            Self::Original(BTreeMap::new())
        }
    }

    pub fn compact(&self) -> bool {
        matches!(self, Self::Blocks { .. })
    }

    // A bulk load leaves split blocks with spare insertion capacity. They are
    // immutable once published. Only the writer will grow touched blocks.
    pub fn finish_load(&mut self) {
        if let Self::Blocks { blocks, .. } = self {
            for block in blocks {
                if let Some(rows) = Arc::get_mut(block) {
                    rows.shrink_to_fit();
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Original(map) => map.len(),
            Self::Blocks { len, .. } => *len,
        }
    }

    pub fn get(&self, path: &Path) -> Option<&Directory> {
        match self {
            Self::Original(map) => map.get(path),
            Self::Blocks { blocks, .. } => {
                let rows = blocks.get(block_at(blocks, path))?;
                Some(&rows[position(rows, path).ok()?].1)
            }
        }
    }

    pub fn contains_key(&self, path: &Path) -> bool {
        self.get(path).is_some()
    }

    pub fn get_mut(&mut self, path: &Path) -> Option<&mut Directory> {
        match self {
            Self::Original(map) => map.get_mut(path),
            Self::Blocks { blocks, .. } => {
                let i = block_at(blocks, path);
                let block = blocks.get_mut(i)?;
                let slot = position(block, path).ok()?;
                Some(&mut Arc::make_mut(block)[slot].1)
            }
        }
    }

    pub fn insert(&mut self, path: Arc<Path>, dir: Directory) -> Option<Directory> {
        match self {
            Self::Original(map) => map.insert(path.to_path_buf(), dir),
            Self::Blocks { blocks, len } => {
                if blocks.is_empty() {
                    let mut first = Vec::with_capacity(ROWS);
                    first.push((path, dir));
                    blocks.push(Arc::new(first));
                    *len = 1;
                    return None;
                }
                let i = block_at(blocks, &path);
                let rows = Arc::make_mut(&mut blocks[i]);
                let slot = match position(rows, &path) {
                    Ok(at) => return Some(std::mem::replace(&mut rows[at].1, dir)),
                    Err(at) => at,
                };
                *len += 1;
                if rows.len() < ROWS {
                    if rows.len() == rows.capacity() {
                        rows.reserve_exact(ROWS - rows.len());
                    }
                    rows.insert(slot, (path, dir));
                } else {
                    let mut tail = Vec::with_capacity(ROWS);
                    tail.extend(rows.drain(ROWS / 2..));
                    if slot < rows.len() {
                        rows.insert(slot, (path, dir));
                    } else {
                        tail.insert(slot - rows.len(), (path, dir));
                    }
                    blocks.insert(i + 1, Arc::new(tail));
                }
                None
            }
        }
    }

    pub fn remove(&mut self, path: &Path) -> Option<Directory> {
        match self {
            Self::Original(map) => map.remove(path),
            Self::Blocks { blocks, len } => {
                let i = block_at(blocks, path);
                let block = blocks.get_mut(i)?;
                let slot = position(block, path).ok()?;
                let removed = Arc::make_mut(block).remove(slot).1;
                *len -= 1;
                if block.is_empty() {
                    blocks.remove(i);
                } else if block.len() < ROWS / 4 {
                    Arc::make_mut(block).shrink_to_fit();
                }
                Some(removed)
            }
        }
    }

    pub fn range(&self, from: RangeFrom<PathBuf>) -> Iter<'_> {
        match self {
            Self::Original(map) => Box::new(map.range(from).map(|(p, d)| (p.as_path(), d))),
            Self::Blocks { blocks, .. } => {
                let i = block_at(blocks, &from.start);
                let at = blocks.get(i).map_or(0, |b| {
                    b.partition_point(|(p, _)| p.as_ref() < from.start.as_path())
                });
                Box::new(
                    blocks[i..]
                        .iter()
                        .flat_map(|b| b.iter())
                        .skip(at)
                        .map(|(p, d)| (p.as_ref(), d)),
                )
            }
        }
    }

    #[cfg(test)]
    pub fn values_mut(&mut self) -> Box<dyn Iterator<Item = &mut Directory> + '_> {
        match self {
            Self::Original(map) => Box::new(map.values_mut()),
            Self::Blocks { blocks, .. } => Box::new(
                blocks
                    .iter_mut()
                    .flat_map(|b| Arc::make_mut(b).iter_mut().map(|(_, d)| d)),
            ),
        }
    }
}
impl<P: AsRef<Path> + ?Sized> Index<&P> for Directories {
    type Output = Directory;
    fn index(&self, p: &P) -> &Directory {
        self.get(p.as_ref())
            .expect("directory in current generation")
    }
}
impl<'a> IntoIterator for &'a Directories {
    type Item = (&'a Path, &'a Directory);
    type IntoIter = Iter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.range(PathBuf::new()..)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(id: i64) -> Directory {
        Directory {
            id,
            parent: 0,
            identity: (0, [0; 16]),
            hidden: false,
            partial: false,
            ignore_rules: false,
            own: LocalTotals::default(),
            summary: Summary::default(),
            name_mask: 0,
            pages: None,
        }
    }
    #[test]
    fn blocks_match_component_order_and_keep_readers_immutable() {
        let mut ordered = Directories::new(false);
        let mut compact = Directories::new(true);
        let key = |n: i64| PathBuf::from(format!("C:\\lab\\{}\\résumé{n}", n % 7));
        for n in (0..3100).rev() {
            for table in [&mut ordered, &mut compact] {
                assert!(table.insert(key(n).into(), item(n)).is_none());
            }
        }
        compact.finish_load();
        let frozen = compact.clone();
        for table in [&mut ordered, &mut compact] {
            for n in (0..3100).step_by(3) {
                assert_eq!(table.remove(&key(n)).unwrap().id, n);
            }
            table.get_mut(&key(1)).unwrap().summary.bytes = 17;
            assert_eq!(table.insert(key(7).into(), item(30000)).unwrap().id, 7);
        }
        assert_eq!(frozen[&key(7)].id, 7);
        assert_eq!(frozen[&key(1)].summary.bytes, 0);
        assert_eq!(frozen[&key(3)].id, 3);
        assert_eq!(ordered.len(), compact.len());
        for start in [0, 1, 37, 880, 1000, 2900] {
            assert!(ordered
                .range(key(start)..)
                .map(|(p, d)| (p, d.id, d.summary))
                .eq(compact
                    .range(key(start)..)
                    .map(|(p, d)| (p, d.id, d.summary))));
        }
        for n in 0..3100 {
            compact.remove(&key(n));
        }
        assert_eq!(compact.len(), 0);
        assert!(compact.get(&key(0)).is_none());
    }
}
