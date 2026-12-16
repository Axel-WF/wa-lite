//! Muted video frame source on Media Foundation, used for WhatsApp GIFs
//! (MP4 videos with `gif_playback`).
//!
//! A [`LoopPlayer`] owns a background thread that decodes the video stream of
//! a file to RGB32 (resized by the source reader's video processor to fit a
//! requested size), keeps at most [`QUEUE_MAX`] decoded frames queued ahead,
//! and stamps each with the instant it is due. The UI polls the newest due
//! frame. A player that is not polled blocks on its full queue and costs no
//! CPU; dropping it stops the thread promptly.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui::{Color32, ColorImage};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::core::{Error, GUID, Interface, PCWSTR};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;

/// Frames decoded ahead of the UI.
const QUEUE_MAX: usize = 3;
/// How often a blocked decoder re-checks the cancel flag.
const WAKE: Duration = Duration::from_millis(50);
/// `next_due` answer while the decoder has not produced the next frame yet.
const POLL_AGAIN: Duration = Duration::from_millis(8);
/// Used when a stream carries no sample durations (100 ns units).
const FALLBACK_FRAME_DURATION: i64 = 333_333;
/// How long `Drop` waits for the thread before detaching it.
const DROP_GRACE: Duration = Duration::from_millis(5);

struct Frame {
    image: ColorImage,
    due: Instant,
}

struct Shared {
    queue: Mutex<VecDeque<Frame>>,
    cv: Condvar,
    cancel: AtomicBool,
    failed: AtomicBool,
    /// Non-looping stream fully decoded and queued.
    eos: AtomicBool,
    /// Thread has exited.
    done: AtomicBool,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, VecDeque<Frame>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A muted video decoded on its own thread. Frames arrive scaled to fit the
/// requested size; see the module docs.
pub struct LoopPlayer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl LoopPlayer {
    /// Start decoding `path` in the background, frames scaled to fit within
    /// `max` (pixels, aspect preserved, never upscaled). With `looping` the
    /// stream wraps at its end; otherwise it plays once and the last frame
    /// stays the last one delivered (see [`Self::finished`]).
    pub fn open(path: &Path, max: [u32; 2], looping: bool) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            cancel: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            eos: AtomicBool::new(false),
            done: AtomicBool::new(false),
        });
        let path = path.to_path_buf();
        let worker = shared.clone();
        let thread = thread::Builder::new()
            .name("gif-player".into())
            .spawn(move || worker_main(&path, max, looping, &worker))
            .ok();
        if thread.is_none() {
            shared.failed.store(true, Ordering::Release);
        }
        Self { shared, thread }
    }

    /// The newest frame that is due, if one arrived since the last call.
    pub fn poll(&mut self) -> Option<ColorImage> {
        let now = Instant::now();
        let mut newest = None;
        {
            let mut q = self.shared.queue();
            while q.front().is_some_and(|f| f.due <= now) {
                newest = q.pop_front().map(|f| f.image);
            }
        }
        if newest.is_some() {
            self.shared.cv.notify_all();
        }
        newest
    }

    /// How long until the next frame is due (for `request_repaint_after`);
    /// `None` when failed or finished.
    pub fn next_due(&self) -> Option<Duration> {
        if self.failed() || self.finished() {
            return None;
        }
        let now = Instant::now();
        Some(
            self.shared
                .queue()
                .front()
                .map_or(POLL_AGAIN, |f| f.due.saturating_duration_since(now)),
        )
    }

    /// Decoding failed (unsupported codec, corrupt file): show the still.
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }

    /// A non-looping player whose last frame has been returned by `poll`.
    /// Always false for looping players.
    pub fn finished(&self) -> bool {
        self.shared.eos.load(Ordering::Acquire) && self.shared.queue().is_empty()
    }
}

impl Drop for LoopPlayer {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Release);
        self.shared.cv.notify_all();
        let Some(handle) = self.thread.take() else { return };
        let deadline = Instant::now() + DROP_GRACE;
        while !self.shared.done.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_micros(200));
        }
        if self.shared.done.load(Ordering::Acquire) {
            let _ = handle.join();
        }
        // Otherwise detach: the thread sees `cancel` after its current read.
    }
}

fn worker_main(path: &Path, max: [u32; 2], looping: bool, shared: &Shared) {
    // Marks the thread done on every exit path.
    struct Done<'a>(&'a Shared);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.done.store(true, Ordering::Release);
        }
    }
    let _done = Done(shared);

    if !ensure_mf() {
        shared.failed.store(true, Ordering::Release);
        return;
    }
    let _com = ComGuard::init();

    let mut base: Option<Instant> = None;
    let mut sink = |image: ColorImage, rel: Duration| -> bool {
        let mut q = shared.queue();
        while q.len() >= QUEUE_MAX {
            if shared.cancel.load(Ordering::Acquire) {
                return false;
            }
            q = shared
                .cv
                .wait_timeout(q, WAKE)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if shared.cancel.load(Ordering::Acquire) {
            return false;
        }
        // Due time on a timeline anchored at the first frame; when decoding
        // (or an unpolled queue) fell behind, shift the timeline instead of
        // dropping frames.
        let now = Instant::now();
        let b = base.get_or_insert(now);
        let mut due = *b + rel;
        if due < now {
            *b += now - due;
            due = now;
        }
        q.push_back(Frame { image, due });
        true
    };

    match decode(path, max, looping, &shared.cancel, &mut sink) {
        Ok(End::Finished) => shared.eos.store(true, Ordering::Release),
        Ok(End::Stopped) => {}
        Err(e) => {
            if !shared.cancel.load(Ordering::Acquire) {
                log::warn!("gif video {}: {e}", path.display());
                shared.failed.store(true, Ordering::Release);
            }
        }
    }
}

/// Process-wide MFStartup (never shut down: players come and go).
fn ensure_mf() -> bool {
    static START: Once = Once::new();
    static OK: AtomicBool = AtomicBool::new(false);
    START.call_once(|| {
        // SAFETY: plain FFI call; MFSTARTUP_FULL = 0.
        let ok = unsafe { MFStartup(MF_VERSION, 0) }.is_ok();
        OK.store(ok, Ordering::Release);
    });
    OK.load(Ordering::Acquire)
}

/// COM MTA for the current thread, released on drop.
struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        // SAFETY: balanced with CoUninitialize in Drop when this succeeded.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

enum End {
    /// Non-looping stream played to its end.
    Finished,
    /// The sink asked to stop or the cancel flag was raised.
    Stopped,
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

/// Fit `src` within `max`, aspect preserved, never upscaled, even sizes >= 2.
fn fit(src: (u32, u32), max: [u32; 2]) -> (u32, u32) {
    let (sw, sh) = (src.0.max(1), src.1.max(1));
    let scale = (f64::from(max[0].max(2)) / f64::from(sw))
        .min(f64::from(max[1].max(2)) / f64::from(sh))
        .min(1.0);
    let even = |v: f64| ((v.round() as u32).max(2)) & !1;
    (even(f64::from(sw) * scale), even(f64::from(sh) * scale))
}

fn fail(msg: &str) -> Error {
    Error::new(E_FAIL, msg)
}

/// Decode the video stream of `path`, handing every frame and its playback
/// offset (continuous across loops) to `sink`, as fast as it accepts them.
fn decode(
    path: &Path,
    max: [u32; 2],
    looping: bool,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(ColorImage, Duration) -> bool,
) -> windows::core::Result<End> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();

    // SAFETY: every call below is a COM/MF call on interfaces owned by this
    // function; raw pointers from Lock/Lock2D are only read between the
    // matching Unlock call and within the reported pitch and frame size.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or_else(|| fail("no attributes"))?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs)?;

        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(VIDEO, true)?;

        let native = reader.GetNativeMediaType(VIDEO, 0)?;
        let src = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE)?);
        let target = fit(src, max);

        let request = |w: u32, h: u32| -> windows::core::Result<()> {
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))?;
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            reader.SetCurrentMediaType(VIDEO, None, &mt)
        };
        // Preferred: the video processor resizes. Otherwise take the native
        // size and scale on the CPU below.
        if request(target.0, target.1).is_err() {
            request(src.0, src.1)?;
        }
        let mut layout = Layout::query(&reader, target)?;

        let mut loop_base = 0i64; // 100 ns units
        loop {
            let mut first_ts: Option<i64> = None;
            let mut prev_ts: Option<i64> = None;
            let mut last_dur = 0i64;
            let mut last_end = 0i64;
            let mut frames = 0u32;
            loop {
                if cancel.load(Ordering::Acquire) {
                    return Ok(End::Stopped);
                }
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut sample = None;
                reader.ReadSample(
                    VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )?;
                if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                    return Err(fail("read error"));
                }
                if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                    layout = Layout::query(&reader, target)?;
                }
                if let Some(sample) = sample {
                    let first = *first_ts.get_or_insert(ts);
                    let mut dur = sample.GetSampleDuration().unwrap_or(0);
                    if dur <= 0 {
                        dur = prev_ts.map_or(0, |p| ts - p);
                    }
                    if dur <= 0 {
                        dur = if last_dur > 0 { last_dur } else { FALLBACK_FRAME_DURATION };
                    }
                    last_dur = dur;
                    prev_ts = Some(ts);
                    last_end = ts - first + dur;
                    let image = to_image(&sample, &layout)?;
                    let rel = (loop_base + ts - first).max(0) as u64 * 100;
                    if !sink(image, Duration::from_nanos(rel)) {
                        return Ok(End::Stopped);
                    }
                    frames += 1;
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
            }
            if frames == 0 {
                return Err(fail("no video frames"));
            }
            if !looping {
                return Ok(End::Finished);
            }
            loop_base += last_end;
            reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(0i64))?;
        }
    }
}

/// Geometry of the reader's current RGB32 output and of the image handed out.
struct Layout {
    /// Decoded frame size.
    w: usize,
    h: usize,
    /// Frame size delivered to the UI.
    out: (usize, usize),
    /// Row stride in bytes when the buffer has no 2D interface (negative =
    /// bottom-up).
    stride: i32,
}

impl Layout {
    unsafe fn query(reader: &IMFSourceReader, target: (u32, u32)) -> windows::core::Result<Self> {
        unsafe {
            let mt = reader.GetCurrentMediaType(VIDEO)?;
            let (w, h) = unpack(mt.GetUINT64(&MF_MT_FRAME_SIZE)?);
            let stride = mt
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map_or((w * 4) as i32, |s| s as i32);
            // The processor honoured the request when sizes agree; otherwise
            // scale down on the CPU.
            let out = if (w, h) == target || w * h <= target.0 * target.1 {
                (w as usize, h as usize)
            } else {
                (target.0 as usize, target.1 as usize)
            };
            Ok(Self { w: w as usize, h: h as usize, out, stride })
        }
    }
}

/// RGB32 sample -> opaque `ColorImage` (nearest-neighbour when the decoded
/// size is larger than the output size).
unsafe fn to_image(sample: &IMFSample, l: &Layout) -> windows::core::Result<ColorImage> {
    unsafe {
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut pitch = 0i32;
        let two_d = buf.cast::<IMF2DBuffer>().ok();
        match &two_d {
            Some(b) => b.Lock2D(&mut ptr, &mut pitch)?,
            None => {
                let mut max_len = 0u32;
                let mut cur_len = 0u32;
                buf.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))?;
                if (cur_len as usize) < l.stride.unsigned_abs() as usize * l.h {
                    buf.Unlock()?;
                    return Err(fail("short buffer"));
                }
                // Top-down start of the picture.
                pitch = l.stride;
                if pitch < 0 {
                    ptr = ptr.add(-(pitch as isize) as usize * (l.h - 1));
                }
            }
        }
        let (ow, oh) = l.out;
        let mut pixels = Vec::with_capacity(ow * oh);
        for y in 0..oh {
            let sy = if oh == l.h { y } else { y * l.h / oh };
            let row = ptr.offset(sy as isize * pitch as isize);
            // BGRX in memory.
            let row = std::slice::from_raw_parts(row, l.w * 4);
            if ow == l.w {
                pixels.extend(row.as_chunks::<4>().0.iter().map(|p| Color32::from_rgb(p[2], p[1], p[0])));
            } else {
                pixels.extend((0..ow).map(|x| {
                    let p = &row[(x * l.w / ow) * 4..][..4];
                    Color32::from_rgb(p[2], p[1], p[0])
                }));
            }
        }
        match &two_d {
            Some(b) => b.Unlock2D()?,
            None => buf.Unlock()?,
        }
        Ok(ColorImage::new([ow, oh], pixels))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Test clip: `frames` frames at `fps`; frame `i` has top half colour
    /// `top(i)` and bottom half pure blue.
    pub(crate) fn top(i: u32) -> [u8; 3] {
        [(25 * i).min(255) as u8, 255 - (25 * i).min(255) as u8, 128]
    }
    pub(crate) const BOTTOM: [u8; 3] = [0, 0, 255];

    pub(crate) fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("walite-video-test-{}-{name}", std::process::id()))
    }

    /// Encode a clip with the Media Foundation sink writer. `None` when no
    /// H.264 encoder is available on this machine.
    pub(crate) fn write_clip(
        path: &Path,
        (w, h): (u32, u32),
        fps: u32,
        frames: u32,
        pixel: &dyn Fn(u32, u32, u32) -> [u8; 3],
    ) -> Option<()> {
        use std::os::windows::ffi::OsStrExt;
        let _com = ComGuard::init();
        if !ensure_mf() {
            return None;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let _ = std::fs::remove_file(path);
        unsafe {
            let writer = MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, None::<&IMFAttributes>).ok()?;
            let size = (u64::from(w) << 32) | u64::from(h);
            let rate = (u64::from(fps) << 32) | 1;
            let make = |subtype: &GUID| -> windows::core::Result<IMFMediaType> {
                let mt = MFCreateMediaType()?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                mt.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
                mt.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
                Ok(mt)
            };
            let out = make(&MFVideoFormat_H264).ok()?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, 1_500_000).ok()?;
            let idx = writer.AddStream(&out).ok()?;
            let inp = make(&MFVideoFormat_RGB32).ok()?;
            // Top-down input rows.
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, (w * 4) as i32 as u32).ok()?;
            writer.SetInputMediaType(idx, &inp, None).ok()?;
            writer.BeginWriting().ok()?;
            let dur = 10_000_000i64 / i64::from(fps);
            for i in 0..frames {
                let len = (w * h * 4) as usize;
                let buf = MFCreateMemoryBuffer(len as u32).ok()?;
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None).ok()?;
                let dst = std::slice::from_raw_parts_mut(p, len);
                for y in 0..h {
                    for x in 0..w {
                        let c = pixel(i, x, y);
                        let o = ((y * w + x) * 4) as usize;
                        dst[o..o + 4].copy_from_slice(&[c[2], c[1], c[0], 255]);
                    }
                }
                buf.Unlock().ok()?;
                buf.SetCurrentLength(len as u32).ok()?;
                let sample = MFCreateSample().ok()?;
                sample.AddBuffer(&buf).ok()?;
                sample.SetSampleTime(i64::from(i) * dur).ok()?;
                sample.SetSampleDuration(dur).ok()?;
                writer.WriteSample(idx, &sample).ok()?;
            }
            writer.Finalize().ok()?;
        }
        Some(())
    }

    pub(crate) fn two_tone(h: u32) -> impl Fn(u32, u32, u32) -> [u8; 3] {
        move |i, _x, y| if y < h / 2 { top(i) } else { BOTTOM }
    }

    pub(crate) fn near(a: Color32, c: [u8; 3]) -> bool {
        let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).abs() <= 14;
        d(a.r(), c[0]) && d(a.g(), c[1]) && d(a.b(), c[2])
    }

    pub(crate) fn top_px(img: &ColorImage) -> Color32 {
        img.pixels()[(img.height() / 4) * img.width() + img.width() / 2]
    }
    fn bottom_px(img: &ColorImage) -> Color32 {
        img.pixels()[(img.height() * 3 / 4) * img.width() + img.width() / 2]
    }

    /// Writes `name` once per test (own file: tests run in parallel).
    pub(crate) fn clip(name: &str, size: (u32, u32)) -> Option<PathBuf> {
        let p = temp(name);
        let ok = write_clip(&p, size, 10, 10, &two_tone(size.1));
        if ok.is_none() {
            eprintln!("skipping: no H.264 encoder via Media Foundation");
        }
        ok.map(|()| p)
    }

    fn collect(path: &Path, max: [u32; 2], looping: bool, limit: usize) -> Vec<(ColorImage, Duration)> {
        let _com = ComGuard::init();
        assert!(ensure_mf());
        let cancel = AtomicBool::new(false);
        let mut out = Vec::new();
        let mut sink = |img: ColorImage, rel: Duration| {
            out.push((img, rel));
            out.len() < limit
        };
        decode(path, max, looping, &cancel, &mut sink).expect("decode");
        out
    }

    #[test]
    fn decodes_one_pass_with_timestamps_and_orientation() {
        let Some(p) = clip("one-pass.mp4", (64, 64)) else { return };
        let frames = collect(&p, [64, 64], false, usize::MAX);
        assert_eq!(frames.len(), 10);
        for (i, (img, rel)) in frames.iter().enumerate() {
            assert_eq!(img.resolution(), [64, 64]);
            assert!(near(top_px(img), top(i as u32)), "frame {i} top {:?}", top_px(img));
            assert!(near(bottom_px(img), BOTTOM), "frame {i} bottom (flipped?) {:?}", bottom_px(img));
            let want = Duration::from_millis(100 * i as u64);
            assert!(rel.abs_diff(want) < Duration::from_millis(5), "frame {i} at {rel:?}");
        }
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn looping_wraps_with_continuous_timeline() {
        let Some(p) = clip("wrap.mp4", (64, 64)) else { return };
        let frames = collect(&p, [64, 64], true, 25);
        assert_eq!(frames.len(), 25);
        for (i, (img, rel)) in frames.iter().enumerate() {
            assert!(near(top_px(img), top(i as u32 % 10)), "frame {i}");
            let want = Duration::from_millis(100 * i as u64);
            assert!(rel.abs_diff(want) < Duration::from_millis(5), "frame {i} at {rel:?}");
        }
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn scales_to_fit_without_upscaling() {
        let Some(p) = clip("scale.mp4", (128, 72)) else { return };
        let one = |max| collect(&p, max, false, 1).remove(0).0;
        let a = one([64, 64]);
        assert_eq!(a.resolution(), [64, 36]);
        assert!(near(top_px(&a), top(0)) && near(bottom_px(&a), BOTTOM));
        assert_eq!(one([1000, 1000]).resolution(), [128, 72]);
        assert_eq!(one([128, 20]).resolution(), [36, 20]);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn player_plays_in_real_time_and_loops() {
        let Some(p) = clip("rt-loop.mp4", (64, 64)) else { return };
        let mut player = LoopPlayer::open(&p, [64, 64], true);
        let start = Instant::now();
        let mut seen: Vec<u32> = Vec::new();
        while start.elapsed() < Duration::from_millis(2600) && !player.failed() {
            if let Some(img) = player.poll() {
                let px = top_px(&img);
                let idx = (0..10)
                    .min_by_key(|&i| i32::from(px.r()).abs_diff(i32::from(top(i)[0])))
                    .unwrap();
                assert!(near(px, top(idx)), "unknown colour {px:?}");
                if seen.last() != Some(&idx) {
                    seen.push(idx);
                }
            }
            assert!(player.next_due().is_some());
            thread::sleep(Duration::from_millis(3));
        }
        assert!(!player.failed());
        assert!(!player.finished());
        // ~26 frame slots in 2.6 s, tolerate startup latency and jitter.
        assert!(seen.len() >= 18, "only {} distinct frames: {seen:?}", seen.len());
        let wraps = seen.windows(2).filter(|w| w[1] < w[0]).count();
        assert!(wraps >= 1, "never looped: {seen:?}");
        for w in seen.windows(2) {
            // A stalled test thread may miss a slot, never go backwards.
            assert!(w[1] == (w[0] + 1) % 10 || w[1] == (w[0] + 2) % 10, "reordered: {seen:?}");
        }
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn one_shot_stops_at_end_and_holds_last_frame() {
        let Some(p) = clip("rt-once.mp4", (64, 64)) else { return };
        let mut player = LoopPlayer::open(&p, [64, 64], false);
        let start = Instant::now();
        let mut last = None;
        let mut count = 0;
        while !player.finished() && start.elapsed() < Duration::from_secs(4) {
            if let Some(img) = player.poll() {
                last = Some(img);
                count += 1;
            }
            thread::sleep(Duration::from_millis(3));
        }
        assert!(player.finished(), "never finished");
        assert!(start.elapsed() >= Duration::from_millis(800), "finished too early");
        assert!(count >= 8, "{count} frames");
        assert!(near(top_px(&last.unwrap()), top(9)), "did not end on the last frame");
        assert!(player.poll().is_none());
        assert_eq!(player.next_due(), None);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn unplayable_file_fails_once_and_drop_is_prompt() {
        let p = temp("garbage.mp4");
        std::fs::write(&p, b"definitely not a video").unwrap();
        let mut player = LoopPlayer::open(&p, [64, 64], true);
        let start = Instant::now();
        while !player.failed() && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(player.failed());
        assert!(player.poll().is_none());
        assert_eq!(player.next_due(), None);
        let missing = LoopPlayer::open(&temp("missing.mp4"), [64, 64], true);
        let t = Instant::now();
        drop(missing);
        drop(player);
        assert!(t.elapsed() < Duration::from_millis(50), "drop took {:?}", t.elapsed());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn dropping_a_busy_player_returns_quickly() {
        let Some(p) = clip("drop.mp4", (64, 64)) else { return };
        let mut player = LoopPlayer::open(&p, [64, 64], true);
        thread::sleep(Duration::from_millis(300)); // queue full, thread parked
        let _ = player.poll();
        let t = Instant::now();
        drop(player);
        assert!(t.elapsed() < Duration::from_millis(50), "drop took {:?}", t.elapsed());
        let _ = std::fs::remove_file(p);
    }

    /// `cargo test --release video::tests::cost -- --ignored --nocapture`
    #[test]
    #[ignore = "measurement"]
    fn cost_of_a_480x270_gif() {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let cpu = || -> Duration {
            let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).unwrap() };
            let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
            Duration::from_nanos((t(k) + t(u)) * 100)
        };
        let p = temp("cost.mp4");
        // Moving diagonal stripes with a little texture: a plausible GIF.
        let pixel = |i: u32, x: u32, y: u32| {
            let v = (((x + 6 * i) / 24 + (y + 3 * i) / 24) % 2 * 120) as u8;
            let n = ((x * 7 + y * 13 + i * 31) % 29) as u8;
            [v.saturating_add(n), 255 - v, 90u8.saturating_add(n)]
        };
        if write_clip(&p, (480, 270), 15, 75, &pixel).is_none() {
            eprintln!("skipping: no encoder");
            return;
        }
        // Decode speed, no pacing.
        let t = Instant::now();
        let c0 = cpu();
        let n = collect(&p, [480, 270], false, usize::MAX).len();
        let wall = t.elapsed();
        eprintln!("decode-only: {n} frames in {wall:?} wall, {:?} cpu => {:?}/frame", cpu() - c0, wall / n as u32);
        // Real-time playback for 5 s, polled the way the UI does.
        let c0 = cpu();
        let t = Instant::now();
        let mut player = LoopPlayer::open(&p, [480, 270], true);
        let mut shown = 0;
        while t.elapsed() < Duration::from_secs(5) {
            if player.poll().is_some() {
                shown += 1;
            }
            thread::sleep(player.next_due().unwrap_or(Duration::from_millis(8)).clamp(Duration::from_millis(1), Duration::from_millis(16)));
        }
        let used = cpu() - c0;
        eprintln!("5 s real time: {shown} frames shown, {used:?} cpu total ({:.1}% of one core)", used.as_secs_f64() / 5.0 * 100.0);
        drop(player);
        let _ = std::fs::remove_file(p);
    }
}
