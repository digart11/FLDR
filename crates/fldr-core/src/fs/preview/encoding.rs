//! Decode bounded preview reads. A BOM is authoritative. Only a known clipped
//! read may discard an incomplete final code point.
#![allow(unsafe_code)] // Windows' active code page is required for legacy exports.

pub(crate) fn decode_text(bytes: &[u8], clipped: bool) -> Option<(String, String)> {
    let (text, label) = if bytes.starts_with(&[255, 254]) || bytes.starts_with(&[254, 255]) {
        let little = bytes[0] == 255;
        let body = &bytes[2..];
        if !clipped && body.len() % 2 != 0 {
            return None;
        }
        let mut words = body.chunks_exact(2).map(|pair| {
            let word = [pair[0], pair[1]];
            if little { u16::from_le_bytes(word) } else { u16::from_be_bytes(word) }
        }).collect::<Vec<_>>();
        if clipped && matches!(words.last(), Some(0xd800..=0xdbff)) {
            words.pop();
        }
        let encoding = if little { "UTF-16 LE" } else { "UTF-16 BE" };
        (String::from_utf16(&words).ok()?, encoding.to_owned())
    } else {
        let bom = bytes.strip_prefix(b"\xef\xbb\xbf");
        let body = bom.unwrap_or(bytes);
        if body.contains(&0) { return None; }
        let label = if bom.is_some() { "UTF-8 BOM" } else { "UTF-8" };
        match std::str::from_utf8(body) {
            Ok(s) => (s.to_owned(), label.to_owned()),
            Err(e) if clipped && e.error_len().is_none() => {
                (std::str::from_utf8(&body[..e.valid_up_to()]).ok()?.to_owned(), label.to_owned())
            }
            Err(_) if bom.is_some() => return None,
            Err(_) => legacy(body, clipped)?,
        }
    };
    if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\x0c')) {
        return None;
    }
    Some((text, label))
}

#[cfg(windows)]
fn code_page(bytes: &[u8], cp: u32) -> Option<String> {
    use windows::Win32::Globalization::{MultiByteToWideChar, MB_ERR_INVALID_CHARS};
    // Legacy ANSI and DBCS pages produce at most one UTF-16 unit per input byte.
    // Preview adapters supply bounded slices, both lengths are checked by the binding.
    let mut words = vec![0u16; bytes.len()];
    let written = unsafe {
        MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes, Some(&mut words))
    };
    if written <= 0 { return None; }
    String::from_utf16(&words[..written as usize]).ok()
}

fn legacy(bytes: &[u8], clipped: bool) -> Option<(String, String)> {
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{GetACP, IsDBCSLeadByteEx};
        let cp = unsafe { GetACP() };
        if cp != 65001 {
            if let Some(text) = code_page(bytes, cp) {
                return Some((text, format!("Windows-{cp}")));
            }
            // A lead byte split by the cap is not invalid text.
            if clipped && bytes.len() > 1 && unsafe { IsDBCSLeadByteEx(cp, *bytes.last()?) }.is_ok() {
                if let Some(text) = code_page(&bytes[..bytes.len() - 1], cp) {
                    return Some((text, format!("Windows-{cp}")));
                }
            }
            if cp != 1252 { return None; }
        }
    }
    #[cfg(not(windows))]
    let _ = clipped;
    Some((bytes.iter().copied().map(windows_1252).collect(), "Windows-1252".into()))
}

fn windows_1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž',
        '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}',
        'ž', 'Ÿ',
    ];
    match byte {
        0x80..=0x9F => HIGH[(byte - 0x80) as usize],
        _ => byte as char,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_clipping_and_binary_controls() {
        for little in [true, false] {
            let mut bytes = if little { vec![255,254] } else { vec![254,255] };
            bytes.extend("東京č📁".encode_utf16().flat_map(|w| if little {w.to_le_bytes()} else {w.to_be_bytes()}));
            assert_eq!(decode_text(&bytes, false).unwrap().0, "東京č📁");
            bytes.pop();
            assert_eq!(decode_text(&bytes, true).unwrap().0, "東京č");
            assert!(decode_text(&bytes, false).is_none());
        }
        assert_eq!(decode_text(b"\xef\xbb\xbfok", false).unwrap().0, "ok");
        assert_eq!(decode_text(b"ok\xe2\x82", true).unwrap().0, "ok");
        assert!(decode_text(b"\xef\xbb\xbf\x80", false).is_none());
        assert!(decode_text(b"PK\x03\x04binary", false).is_none());
        assert!(decode_text(b"\xff\xfe\0\0", false).is_none());
        assert!(decode_text(b"\0abc", false).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_legacy_encodings() {
        assert_eq!(code_page(b"caf\xe9", 1252).as_deref(), Some("café"));
        assert_eq!(code_page(&[0x93, 0xfa, 0x96, 0x7b], 932).as_deref(), Some("日本"));
        assert!(code_page(&[0x93], 932).is_none());
    }
}
