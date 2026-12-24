//! Small absolute-position cache for packed 7z streams.
//!
//! LZMA can request one byte at a time. BCJ2 alternates four packed streams
//! and issues an absolute seek before each read, which invalidates a normal
//! BufReader. Keep one recent window per stream, bounded to 256 KiB in total.

use std::io::{self, Read, Seek, SeekFrom};

const WINDOW: usize = 64 * 1024;

#[derive(Default)]
struct Page {
    start: u64,
    bytes: Vec<u8>,
}

pub(super) struct PackedSource<R> {
    inner: R,
    pos: u64,
    pages: [Page; 4],
}

impl<R> PackedSource<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            pos: 0,
            pages: Default::default(),
        }
    }
}

impl<R: Seek> Seek for PackedSource<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.pos = match from {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Invalid 7z stream position")
            })?,
            SeekFrom::End(_) => self.inner.seek(from)?,
        };
        Ok(self.pos)
    }
}

impl<R: Read + Seek> Read for PackedSource<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(hit) = self.pages.iter().position(|page| {
            self.pos >= page.start && self.pos - page.start < page.bytes.len() as u64
        }) {
            if hit != 0 {
                self.pages[..=hit].rotate_right(1);
            }
        } else {
            self.inner.seek(SeekFrom::Start(self.pos))?;
            self.pages.rotate_right(1);
            let page = &mut self.pages[0];
            page.start = self.pos;
            page.bytes.resize(WINDOW, 0);
            match self.inner.read(&mut page.bytes) {
                Ok(n) => page.bytes.truncate(n),
                Err(error) => {
                    page.bytes.clear();
                    return Err(error);
                }
            }
        }
        let page = &self.pages[0];
        let offset = (self.pos - page.start) as usize;
        let n = buf.len().min(page.bytes.len() - offset);
        buf[..n].copy_from_slice(&page.bytes[offset..offset + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn interleaved_absolute_seeks_reuse_four_windows() {
        let data: Vec<u8> = (0..4 * WINDOW).map(|i| (i % 251) as u8).collect();
        let mut reader = PackedSource::new(Cursor::new(&data));
        for offset in 0..512 {
            for branch in 0..4 {
                let pos = branch * WINDOW + offset;
                reader.seek(SeekFrom::Start(pos as u64)).unwrap();
                let mut byte = [0];
                reader.read_exact(&mut byte).unwrap();
                assert_eq!(byte[0], data[pos]);
                // Only the initial four misses advance the underlying cursor.
                if offset > 0 {
                    assert_eq!(reader.inner.position(), data.len() as u64);
                }
            }
        }
        reader.seek(SeekFrom::End(-2)).unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, &data[data.len() - 2..]);
        assert!(reader
            .seek(SeekFrom::Current(-1 - data.len() as i64))
            .is_err());
    }
}
