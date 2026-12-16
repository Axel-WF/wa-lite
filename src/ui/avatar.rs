//! Circular profile pictures with WhatsApp-style default silhouettes. Owner: UiChrome agent.
//!
//! CONTRACT: used by chat_list (UiChrome) and conversation header / group senders (UiChat).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui::{self, Color32, ColorImage, Painter, Pos2, Rect, Shape, Stroke, TextureHandle, TextureOptions, pos2, vec2};
use tokio::sync::mpsc::UnboundedSender;

use crate::backend::Command;

/// Decoded textures kept across all avatars (least recently drawn go first).
const TEXTURE_CAP: usize = 300;
const DEFAULT_BG: Color32 = Color32::from_rgb(0x6B, 0x6D, 0x6D);
const DEFAULT_FG: Color32 = Color32::from_rgb(0xD0, 0xD2, 0xD2);

struct Job {
    ctx: egui::Context,
    jid: String,
    path: String,
    px: u32,
}

struct Decoded {
    jid: String,
    path: String,
    px: u32,
    image: Option<ColorImage>,
}

/// One pixel size of one avatar. `texture` is None while the decode is in flight.
struct SizedTex {
    px: u32,
    texture: Option<TextureHandle>,
    used: u64,
}

struct Slot {
    path: String,
    sizes: Vec<SizedTex>,
    /// Decoding failed: keep the silhouette and don't retry until the path changes.
    failed: bool,
}

pub struct Avatars {
    slots: HashMap<String, Slot>,
    /// JIDs a `FetchAvatar` was already sent for this session.
    requested: HashSet<String>,
    cmd_tx: UnboundedSender<Command>,
    jobs: Sender<Job>,
    done: Receiver<Decoded>,
    tick: u64,
}

impl Avatars {
    pub fn new(cmd_tx: UnboundedSender<Command>) -> Self {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (done_tx, done) = mpsc::channel::<Decoded>();
        std::thread::Builder::new()
            .name("avatar-decode".to_owned())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let image = decode_circle(&job.path, job.px);
                    let result = Decoded { jid: job.jid, path: job.path, px: job.px, image };
                    if done_tx.send(result).is_err() {
                        break;
                    }
                    job.ctx.request_repaint();
                }
            })
            .expect("spawning the avatar decoder thread");
        Self { slots: HashMap::new(), requested: HashSet::new(), cmd_tx, jobs, done, tick: 0 }
    }

    /// Paint the avatar for `jid` into `rect` (circle). Uses the picture at `path` once
    /// decoded (decode off the UI thread, bounded texture cache); until then, or when `path`
    /// is None, paints the default person/group silhouette. When `path` is None, sends
    /// `Command::FetchAvatar(jid)` at most once per JID per session.
    pub fn paint(
        &mut self,
        ctx: &egui::Context,
        painter: &Painter,
        rect: Rect,
        jid: &str,
        is_group: bool,
        path: Option<&str>,
    ) {
        self.poll(ctx);
        let Some(path) = path else {
            if !self.requested.contains(jid) {
                self.requested.insert(jid.to_owned());
                if self.cmd_tx.send(Command::FetchAvatar(jid.to_owned())).is_err() {
                    log::warn!("backend command channel closed");
                }
            }
            paint_default(painter, rect, is_group);
            return;
        };

        self.tick += 1;
        let px = bucket(rect.width() * ctx.pixels_per_point());
        if !self.slots.get(jid).is_some_and(|s| s.path == path) {
            self.slots.insert(jid.to_owned(), Slot { path: path.to_owned(), sizes: Vec::new(), failed: false });
        }
        let slot = self.slots.get_mut(jid).expect("slot inserted above");
        if !slot.failed {
            match slot.sizes.iter_mut().find(|s| s.px == px) {
                Some(entry) => {
                    entry.used = self.tick;
                    if let Some(tex) = &entry.texture {
                        painter.image(tex.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                        return;
                    }
                }
                None => {
                    slot.sizes.push(SizedTex { px, texture: None, used: self.tick });
                    let job = Job { ctx: ctx.clone(), jid: jid.to_owned(), path: path.to_owned(), px };
                    if self.jobs.send(job).is_err() {
                        slot.failed = true;
                    }
                }
            }
        }
        paint_default(painter, rect, is_group);
    }

    /// Forget the cached texture and fetch request for `jid` (on `UiEvent::AvatarChanged`).
    pub fn invalidate(&mut self, jid: &str) {
        self.slots.remove(jid);
        self.requested.remove(jid);
    }

    /// Move finished decodes into textures.
    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(done) = self.done.try_recv() {
            let Some(slot) = self.slots.get_mut(&done.jid).filter(|s| s.path == done.path) else { continue };
            match done.image {
                Some(image) => {
                    let name = format!("avatar-{}-{}", done.jid, done.px);
                    if let Some(entry) = slot.sizes.iter_mut().find(|s| s.px == done.px) {
                        entry.texture = Some(ctx.load_texture(name, image, TextureOptions::LINEAR));
                    }
                }
                None => {
                    slot.failed = true;
                    slot.sizes.clear();
                }
            }
        }
        self.evict();
    }

    fn evict(&mut self) {
        let total: usize = self.slots.values().map(|s| s.sizes.len()).sum();
        if total <= TEXTURE_CAP {
            return;
        }
        let mut entries: Vec<(u64, String, u32)> = self
            .slots
            .iter()
            .flat_map(|(jid, s)| s.sizes.iter().filter(|e| e.texture.is_some()).map(move |e| (e.used, jid.clone(), e.px)))
            .collect();
        entries.sort_unstable();
        for (_, jid, px) in entries.into_iter().take(total - TEXTURE_CAP + TEXTURE_CAP / 10) {
            if let Some(slot) = self.slots.get_mut(&jid) {
                slot.sizes.retain(|e| e.px != px);
            }
        }
    }
}

/// Texture side for a drawn size in physical pixels: multiples of 16, so that nearby sizes
/// share one texture.
fn bucket(px: f32) -> u32 {
    ((px.max(16.0) / 16.0).ceil() as u32 * 16).min(512)
}

/// Decode, centre-crop to a square of `px` and cut out an anti-aliased circle.
fn decode_circle(path: &str, px: u32) -> Option<ColorImage> {
    let img = image::open(path).ok()?;
    let square = img.resize_to_fill(px, px, image::imageops::FilterType::Lanczos3);
    let mut rgba = square.into_rgba8();
    let r = px as f32 / 2.0;
    for (x, y, p) in rgba.enumerate_pixels_mut() {
        let d = ((x as f32 + 0.5 - r).powi(2) + (y as f32 + 0.5 - r).powi(2)).sqrt();
        let coverage = (r - d + 0.5).clamp(0.0, 1.0);
        p.0[3] = (f32::from(p.0[3]) * coverage).round() as u8;
    }
    Some(ColorImage::from_rgba_unmultiplied([px as usize, px as usize], rgba.as_raw()))
}

/// Grey circle with a person (or, for groups, three people) silhouette.
pub(super) fn paint_default(painter: &Painter, rect: Rect, is_group: bool) {
    let r = rect.width().min(rect.height()) / 2.0;
    let c = rect.center();
    painter.circle_filled(c, r, DEFAULT_BG);
    if is_group {
        person(painter, c, r, -0.58, 0.02, 0.68, None);
        person(painter, c, r, 0.58, 0.02, 0.68, None);
        person(painter, c, r, 0.0, 0.0, 0.9, Some(DEFAULT_BG));
    } else {
        person(painter, c, r, 0.0, 0.0, 1.0, None);
    }
}

/// Head and shoulders, in circle-radius units around `c`, clipped to the avatar disc.
/// `halo` paints a slightly larger silhouette in the background colour first.
fn person(painter: &Painter, c: Pos2, r: f32, dx: f32, dy: f32, scale: f32, halo: Option<Color32>) {
    let color = DEFAULT_FG;
    let at = |x: f32, y: f32| c + vec2(x, y) * r;
    let draw = |grow: f32, color: Color32| {
        // Head.
        painter.circle_filled(at(dx, dy - 0.24 * scale), (0.29 * scale + grow) * r, color);
        // Shoulders: upper part of an ellipse, projected into the disc.
        let (cy, rx, ry) = (dy + 0.98 * scale, 0.74 * scale + grow, 0.74 * scale + grow);
        let points: Vec<Pos2> = (0..40)
            .map(|i| {
                let a = std::f32::consts::TAU * i as f32 / 40.0;
                let (x, y) = (dx + rx * a.cos(), cy + ry * a.sin());
                let len = (x * x + y * y).sqrt();
                let k = if len > 0.99 { 0.99 / len } else { 1.0 };
                at(x * k, y * k)
            })
            .collect();
        painter.add(Shape::convex_polygon(points, color, Stroke::NONE));
    };
    if let Some(bg) = halo {
        draw(0.07, bg);
    }
    draw(0.0, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_rounds_up_to_sixteen() {
        assert_eq!(bucket(1.0), 16);
        assert_eq!(bucket(46.0), 48);
        assert_eq!(bucket(48.0), 48);
        assert_eq!(bucket(4000.0), 512);
    }
}
