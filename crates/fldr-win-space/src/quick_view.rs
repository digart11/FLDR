//! On-demand Windows codecs for the floating viewer. No media objects in the image cache.
use std::path::Path;
use windows::{
    core::{HSTRING, IInspectable, Result},
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::Imaging::*,
    Media::{Core::MediaSource, Playback::*},
    Storage::StorageFile,
};

fn storage_file(path: &Path) -> Result<StorageFile> {
    // WinRT rejects verbatim paths with ERROR_BAD_PATHNAME (0x800700A1).
    // Only translate DOS/UNC forms when they still resolve to the same file.
    let candidate=path.to_str().and_then(|s|{
        if let Some(share)=s.strip_prefix(r"\\?\UNC\") {
            Some(format!(r"\\{share}"))
        } else if let Some(dos)=s.strip_prefix(r"\\?\") {
            (dos.as_bytes().get(1..3)==Some(&b":\\"[..])).then(||dos.to_owned())
        } else {
            s.contains('/').then(||s.replace('/',r"\"))
        }
    });
    let normalized=candidate.as_deref().map(Path::new).filter(|other|{
        matches!((path.canonicalize(),other.canonicalize()),(Ok(a),Ok(b)) if a==b)
    });
    StorageFile::GetFileFromPathAsync(&HSTRING::from(normalized.unwrap_or(path).as_os_str()))?.get()
}

pub struct Bitmap {
    pub rgba: Vec<u8>,
    pub size: (usize, usize),
    pub original: (usize, usize),
}

/// BitmapDecoder delegates HEIF and camera formats to installed Windows codecs.
pub fn bitmap(path: &Path, edge: u32) -> Result<Option<Bitmap>> {
    let stream = storage_file(path)?.OpenReadAsync()?.get()?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?.get()?;
    let (w, h) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
    if w == 0 || h == 0 || w.max(h) > 32768 || u64::from(w) * u64::from(h) > 80_000_000 {
        return Ok(None);
    }
    let original = (decoder.OrientedPixelWidth()? as usize, decoder.OrientedPixelHeight()? as usize);
    let scale = (edge.clamp(1, 4096) as f64 / w.max(h) as f64).min(1.);
    let scaled = |n| (n as f64 * scale).round().max(1.) as u32;
    let (width, height) = (scaled(w), scaled(h));
    let transform = BitmapTransform::new()?;
    transform.SetScaledWidth(width)?;
    transform.SetScaledHeight(height)?;
    transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    let data = decoder.GetPixelDataTransformedAsync(
        BitmapPixelFormat::Rgba8, BitmapAlphaMode::Straight, &transform,
        ExifOrientationMode::RespectExifOrientation, ColorManagementMode::ColorManageToSRgb,
    )?.get()?.DetachPixelData()?;
    let size = if original.0 == w as usize { (width as usize, height as usize) }
               else { (height as usize, width as usize) };
    if data.len() != size.0 * size.1 * 4 { return Ok(None); }
    Ok(Some(Bitmap { rgba: data.to_vec(), size, original }))
}

use windows::{
    core::Interface,
    Graphics::DirectX::Direct3D11::IDirect3DSurface,
    Win32::{
        Graphics::{Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*, Dxgi::{Common::*, IDXGISurface}},
        System::WinRT::{Direct3D11::CreateDirect3D11SurfaceFromDXGISurface,
            RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    },
};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

/// Only called on a dedicated thread. Drop every WinRT object before leaving the MTA.
pub fn in_media_apartment(run: impl FnOnce()) -> Result<()> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) { unsafe { RoUninitialize() } }
    }
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)?; }
    let _apartment = Apartment;
    run();
    Ok(())
}

pub struct VideoFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

// The media device never touches GPUI's immediate context or sprite atlas.
// Only owned pixel bytes cross the thread boundary.
struct VideoTarget {
    surface: IDirect3DSurface,
    texture: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    context: ID3D11DeviceContext,
    size: (u32, u32),
}

impl VideoTarget {
    fn new(size: (u32, u32)) -> Result<Self> {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION,
                Some(&mut device), None, Some(&mut context))?;
            let device = device.ok_or_else(windows::core::Error::empty)?;
            let context = context.ok_or_else(windows::core::Error::empty)?;
            // Media Foundation may internally submit on its own threads.
            let _ = context.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: size.0, Height: size.1, MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                ..Default::default()
            };
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or_else(windows::core::Error::empty)?;
            let dxgi: IDXGISurface = texture.cast()?;
            let surface = CreateDirect3D11SurfaceFromDXGISurface(&dxgi)?.cast()?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.ok_or_else(windows::core::Error::empty)?;
            Ok(Self { surface, texture, staging, context, size })
        }
    }

    fn read(&self) -> Result<VideoFrame> {
        let (width, height) = self.size;
        let stride = width as usize * 4;
        let mut bgra = vec![0; stride * height as usize];
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.CopyResource(&self.staging, &self.texture);
            self.context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            // Map provides height rows of BGRA8, possibly padded to RowPitch.
            for (y, row) in bgra.chunks_exact_mut(stride).enumerate() {
                let src = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                std::ptr::copy_nonoverlapping(src, row.as_mut_ptr(), stride);
            }
            self.context.Unmap(&self.staging, 0);
        }
        for a in bgra[3..].iter_mut().step_by(4) { *a = 255; }
        Ok(VideoFrame { bgra, width, height })
    }
}

pub struct Player {
    pending: Arc<AtomicBool>,
    target: Option<VideoTarget>,
    player: MediaPlayer,
    session: MediaPlaybackSession,
    source: MediaSource,
}

#[derive(Clone, Copy)]
pub enum Event { Opened, Ended, Failed(i32), Changed, Frame }

#[derive(Clone, Copy, Default)]
pub struct Transport {
    pub seconds: i64,
    pub progress: Option<f32>,
    pub duration: i64,
    pub playing: bool,
    pub muted: bool,
    pub volume: f64,
}

impl Player {
    /// Call on a blocking worker. Event handlers only signal the owner and never
    /// capture the player, so a dropped viewer cannot keep the file open.
    pub fn open(path: &Path, video: bool, volume: f64, muted: bool,
        wake: impl Fn(Event) + Send + Sync + 'static) -> Result<Self> {
        let player = MediaPlayer::new()?;
        player.SetAutoPlay(false)?;
        player.CommandManager()?.SetIsEnabled(false)?;
        let session = player.PlaybackSession()?;
        let source = MediaSource::CreateFromStorageFile(&storage_file(path)?)?;
        player.SetVolume(volume.clamp(0.,1.))?;
        player.SetIsMuted(muted)?;
        let pending = Arc::new(AtomicBool::new(false));
        let media = Self { player, session, source, pending: pending.clone(), target: None };
        let wake = std::sync::Arc::new(wake);
        if video {
            media.player.SetIsVideoFrameServerEnabled(true)?;
            let signal = wake.clone();
            media.player.VideoFrameAvailable(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
                move |_, _| {
                    if !pending.swap(true, Ordering::AcqRel) { signal(Event::Frame); }
                    Ok(())
                }
            ))?;
        }
        let opened = wake.clone();
        media.player.MediaOpened(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
            move |_, _| { opened(Event::Opened); Ok(()) }
        ))?;
        let ended = wake.clone();
        media.player.MediaEnded(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
            move |_, _| { ended(Event::Ended); Ok(()) }
        ))?;
        let update = wake.clone();
        let changed = TypedEventHandler::<MediaPlaybackSession, IInspectable>::new(move |_, _| {
            update(Event::Changed);
            Ok(())
        });
        media.session.PositionChanged(&changed)?;
        media.session.NaturalDurationChanged(&changed)?;
        media.session.PlaybackStateChanged(&changed)?;
        media.player.MediaFailed(&TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(
            move |_, args| {
                let code = args.as_ref().and_then(|a| a.ExtendedErrorCode().ok()).map_or(0, |hr|hr.0);
                wake(Event::Failed(code));
                Ok(())
            }
        ))?;
        media.player.SetSource(&media.source)?;
        Ok(media)
    }

    pub fn set_playing(&self, playing: bool) -> Result<()> {
        if playing { self.player.Play() } else { self.player.Pause() }
    }

    pub fn take_frame(&mut self) -> Result<Option<VideoFrame>> {
        if !self.pending.swap(false, Ordering::AcqRel) { return Ok(None); }
        let (w,h) = (self.session.NaturalVideoWidth()?, self.session.NaturalVideoHeight()?);
        if w == 0 || h == 0 { return Ok(None); }
        let scale = (1280. / w.max(h) as f64).min(1.);
        let size = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
        if self.target.as_ref().is_none_or(|t| t.size != size) {
            self.target = Some(VideoTarget::new(size)?);
        }
        let target = self.target.as_ref().unwrap();
        self.player.CopyFrameToVideoSurface(&target.surface)?;
        target.read().map(Some)
    }

    pub fn set_volume(&self, volume: f32) -> Result<()> {
        self.player.SetVolume(volume.clamp(0., 1.) as f64)
    }

    pub fn seek(&self, fraction: f32) -> Result<()> {
        let ticks = self.session.NaturalDuration()?.Duration;
        self.session.SetPosition(TimeSpan { Duration: (ticks as f64 * fraction.clamp(0.,1.) as f64) as i64 })
    }

    pub fn state(&self) -> Transport {
        let position = self.session.Position().map_or(0, |t| t.Duration.max(0));
        let duration = self.session.NaturalDuration().map_or(0, |t| t.Duration.max(0));
        Transport {
            seconds: position / 10_000_000,
            progress: (duration > 0).then(|| (position as f64 / duration as f64) as f32),
            duration: duration / 10_000_000,
            playing: self.session.PlaybackState().ok() == Some(MediaPlaybackState::Playing),
            muted: self.player.IsMuted().unwrap_or(false),
            volume: self.player.Volume().unwrap_or(0.),
        }
    }

    pub fn command(&self, key: &str) -> Result<()> {
        let state = self.state();
        match key {
            "m" => self.player.SetIsMuted(!state.muted),
            "+" | "-" => self.player.SetVolume((state.volume + if key == "+" { 0.1 } else { -0.1 }).clamp(0., 1.)),
            "j" | "l" if state.duration > 0 => {
                let seconds = (state.seconds + if key == "j" { -10 } else { 10 }).clamp(0, state.duration);
                self.session.SetPosition(TimeSpan { Duration: seconds * 10_000_000 })
            }
            _ => Ok(()),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.player.Pause();
        let _ = self.player.Close();
        let _ = self.source.Close();
    }
}

#[cfg(test)]
#[test]
#[ignore = "Requires FLDR_VIDEO_SAMPLES and a Windows media device"]
fn native_frame_server_samples() {
    use std::time::{Duration,Instant};
    for (i,path) in std::env::split_paths(&std::env::var_os("FLDR_VIDEO_SAMPLES").unwrap()).enumerate(){
        std::thread::spawn(move || {
            in_media_apartment(move||{
                let (tx,rx)=std::sync::mpsc::channel();
                let mut player=Player::open(&path,true,0.25,true,move|e|{let _=tx.send(e);}).expect("Player::open");
                let start=Instant::now();
                let mut frames=0;
                let mut opened=false;
                let mut ended=false;
                while start.elapsed()<Duration::from_secs(7){
                    let Ok(event)=rx.recv_timeout(Duration::from_secs(3)) else{break};
                    match event{
                        Event::Opened=>{
                            opened=true;
                            eprintln!("sample {i} opened {:?} duration={}ms {}x{}",start.elapsed(),player.session.NaturalDuration().unwrap().Duration/10000,player.session.NaturalVideoWidth().unwrap(),player.session.NaturalVideoHeight().unwrap());
                            player.set_playing(true).expect("Play");
                        }
                        Event::Failed(code)=>panic!("MediaFailed HRESULT {code:#010x}"),
                        Event::Ended=>{ended=true;break;}
                        _=>{}
                    }
                    if opened && matches!(event,Event::Frame|Event::Opened){
                        match player.take_frame(){
                            Ok(Some(_))=>frames+=1,
                            Err(e)=>panic!("take_frame after {frames} frames: {e:?}"),
                            _=>{}
                        }
                    }
                    if player.state().duration>5 && frames>=15{break;}
                }
                eprintln!("sample {i} frames={frames} ended={ended}");
                assert!(frames>0);
                if player.state().duration<5{assert!(ended);}
            }).expect("MTA");
        }).join().unwrap();
    }
}
