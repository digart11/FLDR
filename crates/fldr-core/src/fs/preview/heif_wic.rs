// Windows owns HEIF/HEVC support. Never run a codec installer or use Shell providers.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use windows::{
    core::Interface,
    Win32::{Foundation::RPC_E_CHANGED_MODE, Graphics::Imaging::*, System::Com::*},
};

const HELP: &str = "Windows couldn't decode this HEIC/HEIF photo. Check HEIF Image Extensions and HEVC Video Extensions in Microsoft Store. If both are installed, the file may be damaged or unsupported.";

#[derive(Clone, Default)]
pub struct DecodeControl {
    stop: Arc<AtomicBool>,
    progress: Option<Arc<dyn Fn(()) + Send + Sync>>,
}
impl DecodeControl {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    pub fn with_progress(mut self, cb: impl Fn(()) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(cb));
        self
    }
    fn check(&self) -> Result<()> {
        if let Some(f) = &self.progress {
            f(());
        }
        ensure!(!self.stop.load(Ordering::Relaxed), "Cancelled");
        Ok(())
    }
}
struct Apartment(bool);
#[allow(unsafe_code)] // Balance only successful CoInitializeEx calls on this thread.
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

// Field order keeps the memory stream alive for the entire decoder lifetime.
// All COM references are dropped on their creating thread before CoUninitialize.
pub struct Photo {
    frame: IWICBitmapFrameDecode,
    decoder: IWICBitmapDecoder,
    factory: IWICImagingFactory,
    _stream: IWICStream,
    _bytes: Vec<u8>,
    _apartment: Apartment,
    tags: Option<exif::Exif>,
    width: u32,
    height: u32,
    orientation: Orientation,
    multiple: bool,
}

#[allow(unsafe_code)] // Windows COM adapter. Source memory outlives the stream, pixel buffers match the bounded stride and height.
impl Photo {
    pub fn open(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(MAX_FILE + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE,
            "HEIF exceeds 128 MiB input limit"
        );
        // Optional metadata must never prevent a codec from reading a photo.
        // Accept only an unambiguous contiguous HEIF Exif preamble. Do not
        // infer offsets from image data or parse an unbounded container.
        let mut starts = bytes
            .windows(10)
            .enumerate()
            .filter(|(_, v)| *v == b"\0\0\0\x06Exif\0\0")
            .map(|(i, _)| i + 10);
        let tags = starts
            .next()
            .filter(|_| starts.next().is_none())
            .and_then(|i| {
                let tiff = &bytes[i..bytes.len().min(i + 65535)];
                if !tiff.starts_with(b"MM\0*") && !tiff.starts_with(b"II*\0") {
                    return None;
                }
                exif::Reader::new().read_raw(tiff.to_vec()).ok()
            });
        // WIC handles container transforms. Avoid applying an EXIF rotation a
        // second time when the image declares a native rotation or mirror.
        let transformed = bytes.windows(4).any(|v| v == b"irot" || v == b"imir");
        let orientation = tags
            .as_ref()
            .filter(|_| !transformed)
            .and_then(|x| x.get_field(Tag::Orientation, In::PRIMARY))
            .and_then(|x| x.value.get_uint(0))
            .and_then(|v| u8::try_from(v).ok())
            .and_then(Orientation::from_exif)
            .unwrap_or(Orientation::NoTransforms);
        unsafe {
            let init = CoInitializeEx(None, COINIT_MULTITHREADED);
            if init != RPC_E_CHANGED_MODE {
                init.ok()?;
            }
            let apartment = Apartment(init.is_ok());
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = factory.CreateStream()?;
            stream.InitializeFromMemory(&bytes).context(HELP)?;
            let decoder: IWICBitmapDecoder =
                CoCreateInstance(&CLSID_WICHeifDecoder, None, CLSCTX_INPROC_SERVER)
                    .context(HELP)?;
            decoder
                .Initialize(&stream, WICDecodeMetadataCacheOnDemand)
                .context(HELP)?;
            let multiple = decoder.GetFrameCount().context(HELP)? != 1;
            let frame = decoder.GetFrame(0).context(HELP)?;
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height).context(HELP)?;
            ensure!(
                width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_PIXELS,
                "Invalid HEIF dimensions or photograph exceeds 80 megapixels"
            );
            Ok(Self {
                frame,
                decoder,
                factory,
                _stream: stream,
                _bytes: bytes,
                _apartment: apartment,
                tags,
                width,
                height,
                orientation,
                multiple,
            })
        }
    }

    fn depth(&self) -> String {
        "8 bit RGBA · Windows".into()
    }
    fn size(&self) -> (usize, usize) {
        let (w, h) = (self.width as usize, self.height as usize);
        if self.orientation.to_exif() >= 5 {
            (h, w)
        } else {
            (w, h)
        }
    }

    fn pixels(
        &self,
        mut source: IWICBitmapSource,
        edge: Option<u32>,
        control: &DecodeControl,
    ) -> Result<DynamicImage> {
        control.check()?;
        unsafe {
            let (mut w, mut h) = (0, 0);
            source.GetSize(&mut w, &mut h)?;
            ensure!(
                w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_PIXELS,
                "Invalid HEIF size"
            );
            if let Some(edge) = edge.filter(|n| *n < w.max(h)) {
                let ratio = f64::from(edge) / f64::from(w.max(h));
                w = ((w as f64 * ratio).round() as u32).max(1);
                h = ((h as f64 * ratio).round() as u32).max(1);
                let scaler = self.factory.CreateBitmapScaler()?;
                scaler
                    .Initialize(&source, w, h, WICBitmapInterpolationModeFant)
                    .context(HELP)?;
                source = scaler.cast()?;
            }
            let convert = self.factory.CreateFormatConverter()?;
            convert
                .Initialize(
                    &source,
                    &GUID_WICPixelFormat32bppRGBA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.,
                    WICBitmapPaletteTypeCustom,
                )
                .context(HELP)?;
            control.check()?;
            let mut buf = RgbaImage::new(w, h);
            convert
                .CopyPixels(std::ptr::null(), w * 4, buf.as_mut())
                .context(HELP)?;
            control.check()?;
            let mut out = DynamicImage::ImageRgba8(buf);
            out.apply_orientation(self.orientation);
            Ok(out)
        }
    }
    pub(crate) fn original(&self, control: &DecodeControl) -> Result<DynamicImage> {
        ensure!(
            !self.multiple,
            "Select a single HEIF still to avoid losing frames"
        );
        self.pixels(self.frame.cast()?, None, control)
    }
    pub fn embedded(&self) -> Option<Picture> {
        let thumb = unsafe {
            self.frame
                .GetThumbnail()
                .or_else(|_| self.decoder.GetThumbnail())
                .ok()?
        };
        let (mut w, mut h) = (0, 0);
        unsafe {
            thumb.GetSize(&mut w, &mut h).ok()?;
        }
        if u64::from(w) * u64::from(h) > 1024 * 1024 {
            return None;
        }
        let ratio = (w as f64 * self.height as f64) / (h as f64 * self.width as f64);
        if !(0.97..=1.03).contains(&ratio) {
            return None;
        }
        Some(self.picture(self.pixels(thumb, None, &DecodeControl::new()).ok()?))
    }
    pub fn render(&self, edge: u32, control: &DecodeControl) -> Result<Picture> {
        Ok(self.picture(self.pixels(self.frame.cast()?, Some(edge), control)?))
    }
}
