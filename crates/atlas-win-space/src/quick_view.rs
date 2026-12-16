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
    StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.get()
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

pub struct Audio {
    player: MediaPlayer,
    session: MediaPlaybackSession,
    source: MediaSource,
}

#[derive(Clone, Copy, Default)]
pub struct Transport {
    pub seconds: i64,
    pub duration: i64,
    pub playing: bool,
    pub muted: bool,
    pub volume: f64,
}

impl Audio {
    /// Call on a blocking worker. Event handlers only signal the owner and never
    /// capture the player, so a dropped viewer cannot keep the file open.
    pub fn open(path: &Path, wake: impl Fn(bool) + Send + Sync + 'static) -> Result<Self> {
        let player = MediaPlayer::new()?;
        player.SetAutoPlay(false)?;
        player.CommandManager()?.SetIsEnabled(false)?;
        let session = player.PlaybackSession()?;
        let source = MediaSource::CreateFromStorageFile(&storage_file(path)?)?;
        let audio = Self { player, session, source };
        let wake = std::sync::Arc::new(wake);
        let update = wake.clone();
        let changed = TypedEventHandler::<MediaPlaybackSession, IInspectable>::new(move |_, _| {
            update(false);
            Ok(())
        });
        audio.session.PositionChanged(&changed)?;
        audio.session.NaturalDurationChanged(&changed)?;
        audio.session.PlaybackStateChanged(&changed)?;
        audio.player.MediaFailed(&TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(
            move |_, _| { wake(true); Ok(()) }
        ))?;
        audio.player.SetSource(&audio.source)?;
        Ok(audio)
    }

    pub fn state(&self) -> Transport {
        Transport {
            seconds: self.session.Position().map_or(0, |t| t.Duration / 10_000_000),
            duration: self.session.NaturalDuration().map_or(0, |t| t.Duration / 10_000_000),
            playing: self.session.PlaybackState().ok() == Some(MediaPlaybackState::Playing),
            muted: self.player.IsMuted().unwrap_or(false),
            volume: self.player.Volume().unwrap_or(0.),
        }
    }

    pub fn command(&self, key: &str) -> Result<()> {
        let state = self.state();
        match key {
            "k" if state.playing => self.player.Pause(),
            "k" => self.player.Play(),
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

impl Drop for Audio {
    fn drop(&mut self) {
        let _ = self.player.Pause();
        let _ = self.player.Close();
        let _ = self.source.Close();
    }
}
