//! Read only the merged image. Layer pixels are skipped with a seek. The
//! decoder retains the output plus a scanline, a row of sums and the RLE index.
use super::{Picture, MAX_EDGE, MIB};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

// Stop just after the layer count. Even a small preview can belong to a
// multi-gigabyte PSB and layer data need never enter the header buffer.
pub(super) fn header(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let mut data = vec![0; 30];
    file.read_exact(&mut data)?;
    for extra in [4, 18] {
        let offset = data.len();
        let section = u32::from_be_bytes(data[offset - 4..].try_into().unwrap()) as usize;
        if offset + section + extra > 16 * MIB as usize {
            break;
        }
        let want = section + extra;
        Read::by_ref(&mut file)
            .take(want as u64)
            .read_to_end(&mut data)?;
        if data.len() < offset + want {
            break;
        }
    }
    Ok(data)
}

pub(super) struct Layout {
    pub thumbnail: Option<std::ops::Range<usize>>,
    composite: Option<u64>,
    alpha: bool,
    psb: bool,
    channels: usize,
    depth: usize,
    mode: u16,
    width: usize,
    height: usize,
}

pub(super) fn layout(data: &[u8], details: &mut Vec<String>) -> Option<Layout> {
    let word = |at: usize| Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?));
    let long =
        |at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize);
    if data.get(..4)? != b"8BPS" || !matches!(word(4)?, 1 | 2) {
        return None;
    }
    let mut header = Layout {
        thumbnail: None,
        composite: None,
        alpha: false,
        psb: word(4)? == 2,
        channels: word(12)? as usize,
        depth: word(22)? as usize,
        mode: word(24)?,
        width: long(18)?,
        height: long(14)?,
    };
    let mode = match header.mode {
        0 => "Bitmap",
        1 => "Grayscale",
        2 => "Indexed",
        3 => "RGB",
        4 => "CMYK",
        7 => "Multichannel",
        8 => "Duotone",
        9 => "Lab",
        _ => "Unknown mode",
    };
    let (w, h) = (header.width, header.height);
    details.push(format!(
        "{w} × {h} · {:.1} MP · {mode} · {} bits/channel",
        w as f64 * h as f64 / 1e6,
        header.depth
    ));
    let resources = 30usize.checked_add(long(26)?)?;
    let mut at = resources.checked_add(4)?;
    let end = at.checked_add(long(resources)?)?;
    let mut merged = true;
    for _ in 0..4096 {
        if at + 12 > end || data.get(at..at + 4) != Some(b"8BIM".as_slice()) {
            break;
        }
        let id = word(at + 4)?;
        at += 6;
        at += (1 + *data.get(at)? as usize).next_multiple_of(2);
        let length = long(at)?;
        at += 4;
        if length > end.saturating_sub(at) || length > data.len().saturating_sub(at) {
            break;
        }
        match id {
            1036 if length > 28 && long(at)? == 1 => header.thumbnail = Some(at + 28..at + length),
            1057 if length >= 5 => merged = data[at + 4] != 0,
            1039 if length >= 132 && details.len() == 1 => details.push(
                super::profile_name(&data[at + 128..at + length])
                    .unwrap_or_else(|| "Embedded ICC".into()),
            ),
            _ => {}
        }
        at += length.next_multiple_of(2);
    }
    let n = if header.psb { 8 } else { 4 };
    let size = |at: usize| {
        data.get(at..at + n)
            .map(|s| s.iter().fold(0u64, |v, b| (v << 8) | u64::from(*b)))
    };
    if let Some(length) = size(end) {
        if merged {
            header.composite = length.checked_add((end + n) as u64);
        }
        if length >= n as u64 + 2 && size(end + n).is_some_and(|v| v >= 2) {
            if let Some(count) = word(end + 2 * n).map(|v| v as i16) {
                header.alpha = count < 0;
                details.push(format!("{} layers", count.unsigned_abs()));
            }
        }
    }
    Some(header)
}

fn unpack(mut encoded: &[u8], mut row: &mut [u8]) -> Option<()> {
    while !row.is_empty() {
        let (&control, rest) = encoded.split_first()?;
        encoded = rest;
        match control {
            128 => continue,
            0..=127 => {
                let len = control as usize + 1;
                row.get_mut(..len)?.copy_from_slice(encoded.get(..len)?);
                encoded = &encoded[len..];
                row = &mut row[len..];
            }
            _ => {
                let len = 257 - control as usize;
                row.get_mut(..len)?.fill(*encoded.first()?);
                encoded = &encoded[1..];
                row = &mut row[len..];
            }
        }
    }
    Some(())
}

pub(super) fn composite(
    path: &Path,
    header: &Layout,
    edge: u32,
    cancelled: impl Fn() -> bool,
) -> Option<Picture> {
    let (w, h) = (header.width, header.height);
    let colors = match header.mode {
        1 => 1,
        3 => 3,
        _ => return None,
    };
    let planes = colors + usize::from(header.alpha);
    let bytes = match header.depth {
        8 => 1,
        16 => 2,
        _ => return None,
    };
    if w == 0
        || h == 0
        || w.max(h) > 32768
        || w * h > 48_000_000
        || !(planes..=56).contains(&header.channels)
        || w * h * bytes * planes > 192 * 1024 * 1024
        || cancelled()
    {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(header.composite?)).ok()?;
    let mut source = BufReader::new(file.take(192 * MIB));
    let mut code = [0; 2];
    source.read_exact(&mut code).ok()?;
    let compression = u16::from_be_bytes(code);
    if compression > 3 {
        return None;
    }
    let mut lengths = Vec::new();
    if compression == 1 {
        let n = if header.psb { 4 } else { 2 };
        for i in 0..h * header.channels {
            if i % 4096 == 0 && cancelled() {
                return None;
            }
            let mut entry = [0; 4];
            source.read_exact(&mut entry[4 - n..]).ok()?;
            lengths.push(u32::from_be_bytes(entry) as usize);
        }
    }
    let mut stream: Box<dyn Read> = if compression >= 2 {
        Box::new(flate2::read::ZlibDecoder::new(source))
    } else {
        Box::new(source)
    };
    let scale = (edge.clamp(1, MAX_EDGE) as f64 / w.max(h) as f64).min(1.);
    let dw = ((w as f64 * scale).round() as usize).max(1);
    let dh = ((h as f64 * scale).round() as usize).max(1);
    let mut rgba = vec![255; dw * dh * 4];
    let mut row = vec![0u8; w * bytes];
    let mut packed = Vec::new();
    let mut sums = vec![0u64; dw];
    for channel in 0..planes {
        let mut y = 0;
        for dy in 0..dh {
            sums.fill(0);
            let y0 = y;
            while y < (dy + 1) * h / dh {
                if cancelled() {
                    return None;
                }
                if compression == 1 {
                    let len = lengths[channel * h + y];
                    if len > 2 * row.len() + 128 {
                        return None;
                    }
                    packed.resize(len, 0);
                    stream.read_exact(&mut packed).ok()?;
                    unpack(&packed, &mut row)?;
                } else {
                    stream.read_exact(&mut row).ok()?;
                }
                if compression == 3 {
                    let mut previous = 0u16;
                    for sample in row.chunks_exact_mut(bytes) {
                        if bytes == 1 {
                            sample[0] = sample[0].wrapping_add(previous as u8);
                            previous = u16::from(sample[0]);
                        } else {
                            previous =
                                previous.wrapping_add(u16::from_be_bytes([sample[0], sample[1]]));
                            sample.copy_from_slice(&previous.to_be_bytes());
                        }
                    }
                }
                for (dx, sum) in sums.iter_mut().enumerate() {
                    for x in dx * w / dw..(dx + 1) * w / dw {
                        *sum += if bytes == 1 {
                            u64::from(row[x])
                        } else {
                            u64::from(u16::from_be_bytes([row[x * 2], row[x * 2 + 1]]))
                        };
                    }
                }
                y += 1;
            }
            for (dx, &sum) in sums.iter().enumerate() {
                let count = ((y - y0) * ((dx + 1) * w / dw - dx * w / dw)) as u64;
                let divisor = if bytes == 1 { count } else { count * 257 };
                let value = ((sum + divisor / 2) / divisor) as u8;
                let start = (dy * dw + dx) * 4;
                if channel == colors {
                    rgba[start + 3] = value;
                } else if colors == 1 {
                    rgba[start..start + 3].fill(value);
                } else {
                    rgba[start + channel] = value;
                }
            }
        }
    }
    // A negative layer count marks Photoshop's white-matted transparency
    // channel. Ordinary extra channels are spot/selection data, not opacity.
    if header.alpha {
        for pixel in rgba.chunks_exact_mut(4) {
            let a = u32::from(pixel[3]);
            if a == 255 {
                continue;
            }
            for c in &mut pixel[..3] {
                *c = if a == 0 {
                    0
                } else {
                    ((u32::from(*c).saturating_sub(255 - a) * 255 + a / 2) / a) as u8
                };
            }
        }
    }
    Some(Picture {
        rgba,
        size: (dw, dh),
        original: (w, h),
        exif: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packbits_literals_runs_padding_and_overflow() {
        let mut row = [0; 5];
        assert_eq!(unpack(&[128, 1, 8, 9, 254, 4], &mut row), Some(()));
        assert_eq!(row, [8, 9, 4, 4, 4]);
        assert_eq!(unpack(&[250, 1], &mut row), None);
        assert_eq!(unpack(&[1, 0], &mut row), None);
    }
}
