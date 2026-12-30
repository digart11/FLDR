//! Read-only standard-user USN access. NTFS omits names in this mode.
//! Keep complete MFT references (including the sequence), never infer a path.
use super::*;
use windows_sys_copy::Win32::System::Ioctl::FSCTL_READ_UNPRIVILEGED_USN_JOURNAL;

fn root(letter: char) -> io::Result<Volume> {
    if !letter.is_ascii_alphabetic() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = [letter as u16, 58, 92, 0];
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(Volume(h))
}

pub fn checkpoint(letter: char) -> io::Result<JournalState> {
    let h = root(letter)?;
    query_journal_handle(h.0)
}

#[repr(C)]
struct ReadV1 {
    start: i64,
    reasons: u32,
    close: u32,
    timeout: u64,
    wait: u64,
    id: u64,
    min: u16,
    max: u16,
    reserved: u32,
}

#[derive(Debug, Copy, Clone)]
pub struct ChangeRef {
    pub file: u64,
    pub parent: u64,
    pub reason: u32,
    pub directory: bool,
}

fn decode(
    mut data: &[u8],
    first: i64,
    end: i64,
    emit: &mut impl FnMut(ChangeRef) -> bool,
) -> io::Result<()> {
    while !data.is_empty() {
        if data.len() < 60 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let len = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
        if len < 60 || len > data.len() || len % 8 != 0 || data[4..6] != [2, 0] {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let usn = i64::from_le_bytes(data[24..32].try_into().unwrap());
        if usn < first {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if usn >= end {
            break;
        }
        let r = ChangeRef {
            file: u64::from_le_bytes(data[8..16].try_into().unwrap()),
            parent: u64::from_le_bytes(data[16..24].try_into().unwrap()),
            reason: u32::from_le_bytes(data[40..44].try_into().unwrap()),
            directory: u32::from_le_bytes(data[52..56].try_into().unwrap())
                & FILE_ATTRIBUTE_DIRECTORY
                != 0,
        };
        if !emit(r) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        data = &data[len..];
    }
    Ok(())
}

/// Return only the fence actually consumed. Any interruption invalidates replay.
pub fn replay(
    letter: char,
    id: u64,
    mut start: i64,
    mut emit: impl FnMut(ChangeRef) -> bool,
) -> Result<JournalState, CheckpointError> {
    let h = root(letter)?;
    let fence = query_journal_handle(h.0)?;
    if id != fence.id {
        return Err(CheckpointError::JournalChanged);
    }
    if start < fence.first_usn.max(fence.lowest_valid_usn) || start > fence.next_usn {
        return Err(CheckpointError::JournalTruncated);
    }
    let mut buf = vec![0u8; 256 * 1024];
    while start < fence.next_usn {
        let req = ReadV1 {
            start,
            reasons: u32::MAX,
            close: 0,
            timeout: 0,
            wait: 0,
            id,
            min: 2,
            max: 2,
            reserved: 0,
        };
        let n = ioctl(h.0, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, &req, &mut buf)?;
        if n < 8 {
            return Err(CheckpointError::JournalTruncated);
        }
        let next = i64::from_le_bytes(buf[..8].try_into().unwrap());
        if next <= start {
            return Err(CheckpointError::JournalTruncated);
        }
        decode(&buf[8..n], start, fence.next_usn, &mut emit)?;
        start = next;
    }
    if query_journal_handle(h.0)?.id != id {
        return Err(CheckpointError::JournalChanged);
    }
    Ok(fence)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nameless_usn_requires_complete_v2_records_and_keeps_sequence() {
        let mut data = [0u8; 64];
        data[..4].copy_from_slice(&64u32.to_le_bytes());
        data[4] = 2;
        data[15] = 77;
        data[16] = 9;
        data[24] = 10;
        let mut v = vec![];
        decode(&data, 9, 11, &mut |r| {
            v.push(r);
            true
        })
        .unwrap();
        assert_eq!((v[0].file, v[0].parent), (77u64 << 56, 9));
        decode(&data, 9, 10, &mut |_| panic!()).unwrap();
        assert!(decode(&data, 9, 11, &mut |_| false).is_err());
        assert!(decode(&data[..63], 9, 11, &mut |_| true).is_err());
        data[4] = 3;
        assert!(decode(&data, 9, 11, &mut |_| true).is_err());
    }
}
