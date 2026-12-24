use super::*;
use image::{AnimationDecoder, ImageDecoder, metadata::LoopCount};
use std::{io::Cursor, time::Duration};

struct Sample {
    image: Arc<RenderImage>,
    alpha: bool,
    delay: Duration,
}

impl Viewer {
    pub(super) fn animate(&mut self, frame: &Frame, serial: u64, w: &Window, cx: &mut Context<Self>) {
        let Some(data) = frame.animation.clone() else { return; };

        let generation = self.generation.clone();
        let turn = frame.turn;
        // Rendezvous gives the decoder exactly one frame of lookahead. Dropping
        // the GPUI task disconnects even a producer waiting on a long delay.
        let (tx, rx) = flume::bounded(0);
        self.rt.spawn_blocking(move || {
            let cancelled = || generation.load(Ordering::Acquire) != serial || tx.is_disconnected();
            // Rewind the same validated bytes on each pass.
            let mut pass = 0u64;
            loop {
                if cancelled() { return None; }
                let (mut frames, plays) = decode(&data)?;
                let mut count = 0;
                while !cancelled() {
                    let Some(frame) = frames.next() else { break; };
                    let frame = frame.ok()?;
                    if cancelled() { return None; }
                    let (num, den) = frame.delay().numer_denom_ms();
                    let delay = if num == 0 { Duration::from_millis(100) }
                        else { Duration::from_secs_f64(num as f64 / den as f64 / 1000.) };
                    let mut buf = frame.into_buffer();
                    let mut alpha = false;
                    for pixel in buf.chunks_exact_mut(4) {
                        alpha |= pixel[3] < 255;
                        pixel.swap(0, 2);
                    }
                    let buf = match turn {
                        1 => image::imageops::rotate90(&buf),
                        2 => image::imageops::rotate180(&buf),
                        3 => image::imageops::rotate270(&buf),
                        _ => buf,
                    };
                    let image = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                    tx.send(Sample { image, alpha, delay }).ok()?;
                    count += 1;
                }
                pass += 1;
                if count < 2 || plays.is_some_and(|n| pass >= n) { return Some(()); }
            }
        });
        let (resume, wake) = flume::bounded(1);
        self.resume_animation = Some(resume);
        self.animation = Some(cx.spawn_in(w, async move |weak,cx| {
            while let Ok(sample) = rx.recv_async().await {
                while !weak.update(cx, |this,_| this.awake).unwrap_or(false) {
                    if wake.recv_async().await.is_err() { return; }
                }
                let deadline = Instant::now() + sample.delay;
                let accepted = weak.update_in(cx, |this,w,cx| {
                    if this.generation.load(Ordering::Acquire) != serial { return false; }
                    this.animation_alpha |= sample.alpha;
                    let old = this.current.replace(sample.image)
                        .or_else(|| this.active.as_ref()?.image.clone());
                    if let Some(old) = old { let _ = w.drop_image(old); }
                    cx.notify();
                    true
                }).unwrap_or(false);
                if !accepted { break; }
                smol::Timer::at(deadline).await;
            }
        }));
    }
}

fn decode(data: &[u8]) -> Option<(image::Frames<'_>, Option<u64>)> {
    let input = Cursor::new(data);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(96 << 20);
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    let bounded = |(w,h): (u32,u32)| u64::from(w) * u64::from(h) <= 8_388_608;
    let plays = |count| match count {
        LoopCount::Infinite => None,
        LoopCount::Finite(n) => Some(u64::from(n.get())),
    };
    match image::guess_format(data).ok()? {
        image::ImageFormat::Gif => {
            let mut d = image::codecs::gif::GifDecoder::new(input).ok()?;
            if !bounded(d.dimensions()) { return None; }
            d.set_limits(limits).ok()?;
            Some((d.into_frames(), gif_plays(data)))
        }
        image::ImageFormat::Png => {
            let d = image::codecs::png::PngDecoder::with_limits(input, limits).ok()?;
            if !bounded(d.dimensions()) || !d.is_apng().ok()? { return None; }
            let d = d.apng().ok()?;
            let n = plays(d.loop_count());
            Some((d.into_frames(), n))
        }
        image::ImageFormat::WebP => {
            let mut d = image::codecs::webp::WebPDecoder::new(input).ok()?;
            if !bounded(d.dimensions()) || !d.has_animation() { return None; }
            d.set_limits(limits).ok()?;
            let n = plays(d.loop_count());
            Some((d.into_frames(), n))
        }
        _ => None,
    }
}

// image maps absent GIF repeat information to Infinite. Walk extension
// sub-blocks before the first image to distinguish once from forever.
fn gif_plays(data: &[u8]) -> Option<u64> {
    let packed = data[10];
    let mut pos = 13 + if packed & 128 != 0 { 6 << (packed & 7) } else { 0 };
    while data.get(pos) == Some(&0x21) {
        let app = data.get(pos+1) == Some(&0xff);
        pos += 2;
        if app && data.get(pos..pos+17).is_some_and(|b| {
            b[0] == 11 && (&b[1..12] == b"NETSCAPE2.0" || &b[1..12] == b"ANIMEXTS1.0")
                && b[12..14] == [3,1]
        }) {
            let repeats = u16::from_le_bytes([data[pos+14],data[pos+15]]);
            return (repeats != 0).then_some(u64::from(repeats)+1);
        }
        while let Some(&n) = data.get(pos) {
            pos += n as usize + 1;
            if n == 0 { break; }
        }
    }
    Some(1)
}
