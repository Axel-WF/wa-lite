//! File-type detection, image preparation for sending, and audio playback.
//! Owner: actions agent.

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ExtendedColorType, GenericImageView, RgbImage};
use rodio::buffer::SamplesBuffer;
use rodio::{ChannelCount, Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, SampleRate};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendKind {
    Image,
    Video,
    Document,
}

pub struct PreparedImage {
    /// JPEG q85, longest side ≤ 2560.
    pub jpeg: Vec<u8>,
    /// JPEG q60, longest side 96.
    pub thumb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

const MAX_SIDE: u32 = 2560;
const THUMB_SIDE: u32 = 96;

/// By lowercase extension: jpg/jpeg/png/webp/gif → Image, mp4/mov/3gp → Video, else Document.
pub fn detect(path: &Path) -> SendKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("jpg" | "jpeg" | "png" | "webp" | "gif") => SendKind::Image,
        Some("mp4" | "mov" | "3gp") => SendKind::Video,
        _ => SendKind::Document,
    }
}

/// Decode any supported image (GIF: first frame), downscale to ≤ 2560 px and re-encode as
/// JPEG, plus a 96 px thumbnail. Transparent pixels are composited onto white.
pub fn prepare_image(bytes: &[u8]) -> anyhow::Result<PreparedImage> {
    let img = image::load_from_memory(bytes).context("unsupported or corrupt image")?;
    let (w, h) = img.dimensions();
    let rgb = if w.max(h) > MAX_SIDE {
        flatten(&img.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Lanczos3))
    } else {
        flatten(&img)
    };
    let (width, height) = rgb.dimensions();
    let thumb = DynamicImage::ImageRgb8(rgb.clone()).thumbnail(THUMB_SIDE, THUMB_SIDE);
    Ok(PreparedImage {
        jpeg: encode_jpeg(&rgb, 85)?,
        thumb: encode_jpeg(&thumb.to_rgb8(), 60)?,
        width,
        height,
    })
}

fn flatten(img: &DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let mut out = RgbImage::new(rgba.width(), rgba.height());
    for (dst, src) in out.pixels_mut().zip(rgba.pixels()) {
        let a = u16::from(src[3]);
        for c in 0..3 {
            let v = u16::from(src[c]) * a + 255 * (255 - a);
            dst[c] = ((v + 127) / 255) as u8;
        }
    }
    out
}

fn encode_jpeg(img: &RgbImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality).encode(
        img.as_raw(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgb8,
    )?;
    Ok(out)
}

struct Audio {
    sink: MixerDeviceSink,
    player: Option<Player>,
}

thread_local! {
    static AUDIO: RefCell<Option<Audio>> = const { RefCell::new(None) };
}

const OPUS_RATE: SampleRate = SampleRate::new(48_000).unwrap();

enum Loaded {
    Pcm(SamplesBuffer),
    Decoded(Decoder<BufReader<File>>),
}

/// Full Ogg/Opus decode at 48 kHz with encoder delay and end-trim applied.
fn decode_opus(file: File) -> anyhow::Result<SamplesBuffer> {
    use opus_pure::{MAX_PACKET_SAMPLES, OggOpusReader, Trim};

    let mut reader = OggOpusReader::new(BufReader::new(file))?;
    let channels = usize::from(reader.head().channel_count);
    let mut decoder = reader.head().decoder(OPUS_RATE.get() as i32)?;
    let mut trim = Trim::new(reader.head(), OPUS_RATE.get() as i32, channels)?;
    let mut block = vec![0.0f32; MAX_PACKET_SAMPLES * channels];
    let mut pcm = Vec::new();
    for packet in reader.packets() {
        let packet = packet?;
        let n = decoder.decode(&packet.data, MAX_PACKET_SAMPLES, &mut block)?;
        pcm.extend_from_slice(trim.keep(&packet, &block[..n * channels]));
    }
    let channels = u16::try_from(channels).ok().and_then(ChannelCount::new).context("no audio channels")?;
    Ok(SamplesBuffer::new(channels, OPUS_RATE, pcm))
}

fn load(path: &Path) -> anyhow::Result<Loaded> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 4];
    let is_ogg = file.read_exact(&mut magic).is_ok() && &magic == b"OggS";
    file.rewind()?;
    if is_ogg {
        match decode_opus(file.try_clone()?) {
            Ok(buf) => return Ok(Loaded::Pcm(buf)),
            Err(e) => {
                log::warn!("opus decode failed for {}: {e:#}", path.display());
                file.rewind()?;
            }
        }
    }
    Ok(Loaded::Decoded(Decoder::try_from(file)?))
}

fn start(path: &Path) -> anyhow::Result<()> {
    let loaded = load(path)?;
    AUDIO.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let mut sink = DeviceSinkBuilder::open_default_sink()?;
            sink.log_on_drop(false);
            *slot = Some(Audio { sink, player: None });
        }
        let audio = slot.as_mut().expect("initialised above");
        let player = Player::connect_new(audio.sink.mixer());
        match loaded {
            Loaded::Pcm(buf) => player.append(buf),
            Loaded::Decoded(dec) => player.append(dec),
        }
        audio.player = Some(player);
        Ok(())
    })
}

/// Play an audio file (Ogg/Opus via opus-pure, other formats via rodio's decoder), stopping
/// any current playback. Falls back to opening the file with the default app. Call from the
/// UI thread (the output device lives in a thread-local).
pub fn play(path: &Path) -> anyhow::Result<()> {
    stop();
    if let Err(e) = start(path) {
        log::warn!("in-app playback failed for {}: {e:#}", path.display());
        open::that(path).with_context(|| format!("cannot play or open {}", path.display()))?;
    }
    Ok(())
}

pub fn stop() {
    AUDIO.with(|cell| {
        if let Some(audio) = cell.borrow_mut().as_mut() {
            audio.player = None;
        }
    });
}

fn with_player<R>(f: impl FnOnce(&Player) -> R) -> Option<R> {
    AUDIO.with(|cell| cell.borrow().as_ref().and_then(|a| a.player.as_ref()).map(f))
}

/// Whether something is currently playing (loaded and not paused).
pub fn is_playing() -> bool {
    with_player(|p| !p.empty() && !p.is_paused()).unwrap_or(false)
}

/// Whether a track is loaded and not finished (playing or paused).
pub fn is_active() -> bool {
    with_player(|p| !p.empty()).unwrap_or(false)
}

pub fn is_paused() -> bool {
    with_player(|p| p.is_paused()).unwrap_or(false)
}

/// Pause if playing, resume if paused.
pub fn toggle_pause() {
    with_player(|p| if p.is_paused() { p.play() } else { p.pause() });
}

/// Playback position of the loaded track.
pub fn position() -> Duration {
    with_player(Player::get_pos).unwrap_or_default()
}

/// Jump to `pos` in the loaded track.
pub fn seek(pos: Duration) {
    if let Some(Err(e)) = with_player(|p| p.try_seek(pos)) {
        log::warn!("audio seek failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_by_extension() {
        assert_eq!(detect(Path::new("C:/x/Photo.JPG")), SendKind::Image);
        assert_eq!(detect(Path::new("a.webp")), SendKind::Image);
        assert_eq!(detect(Path::new("a.gif")), SendKind::Image);
        assert_eq!(detect(Path::new("clip.MOV")), SendKind::Video);
        assert_eq!(detect(Path::new("clip.3gp")), SendKind::Video);
        assert_eq!(detect(Path::new("doc.pdf")), SendKind::Document);
        assert_eq!(detect(Path::new("noext")), SendKind::Document);
    }

    #[test]
    fn prepare_image_downscales_and_thumbs() {
        let src = image::RgbaImage::from_fn(4000, 1000, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        src.write_to(&mut png, image::ImageFormat::Png).unwrap();

        let p = prepare_image(png.get_ref()).unwrap();
        assert_eq!((p.width, p.height), (2560, 640));
        let full = image::load_from_memory(&p.jpeg).unwrap();
        assert_eq!(full.dimensions(), (2560, 640));
        let thumb = image::load_from_memory(&p.thumb).unwrap();
        let (tw, th) = thumb.dimensions();
        assert_eq!(tw.max(th), 96);
        assert!(th < tw);
    }

    #[test]
    fn prepare_image_rejects_garbage() {
        assert!(prepare_image(b"not an image").is_err());
    }
}
