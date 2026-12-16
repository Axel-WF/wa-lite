//! UI-side cache for inline GIF videos (WhatsApp GIFs are MP4s).
//!
//! Policy, owned here so the bubble code only passes two booleans:
//! * hovered: the GIF loops while the pointer is over it;
//! * otherwise, a GIF the caller marks `autoplay_once` plays exactly one pass
//!   the first time it is painted this session, then holds its last frame;
//! * otherwise the last decoded frame is held (even after the player was
//!   stopped), and `paint` returns false while there is none yet.
//!
//! Decoding only runs for GIFs painted this frame: [`GifPlayers::end_frame`]
//! drops the players of everything that scrolled away or was closed (their
//! last frame stays as a held texture).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use eframe::egui::epaint::RectShape;
use eframe::egui::{Color32, Context, Painter, Pos2, Rect, TextureHandle, TextureOptions};

use crate::video::LoopPlayer;

/// Simultaneously decoding players.
const MAX_PLAYERS: usize = 4;
/// Entries (held textures) kept after their players stopped.
const MAX_HELD: usize = 48;
/// Decode size bounds in pixels per side.
const MIN_PX: f32 = 16.0;
const MAX_PX: f32 = 1280.0;

struct Running {
    player: LoopPlayer,
    looping: bool,
}

struct Entry {
    path: String,
    /// Last decoded frame, kept after the player stops.
    tex: Option<TextureHandle>,
    running: Option<Running>,
    failed: bool,
    last_pass: u64,
}

impl Entry {
    fn new(path: &str) -> Self {
        Self { path: path.to_owned(), tex: None, running: None, failed: false, last_pass: 0 }
    }
}

pub struct GifPlayers {
    entries: HashMap<String, Entry>,
    /// Ids that already used their one autoplay pass this session.
    autoplayed: HashSet<String>,
    pass: u64,
}

impl Default for GifPlayers {
    fn default() -> Self {
        Self::new()
    }
}

impl GifPlayers {
    pub fn new() -> Self {
        Self { entries: HashMap::new(), autoplayed: HashSet::new(), pass: 1 }
    }

    /// Paint the GIF of message `id` (local file `path`) into `rect`, rounded
    /// by `radius`, center-cropped to fill. Returns false when there is
    /// nothing to show yet (not started, still loading, failed): the caller
    /// then paints the still thumbnail.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        ctx: &Context,
        painter: &Painter,
        rect: Rect,
        radius: f32,
        id: &str,
        path: &str,
        hovered: bool,
        autoplay_once: bool,
    ) -> bool {
        let pass = self.pass;
        let entry = self.entries.entry(id.to_owned()).or_insert_with(|| Entry::new(path));
        if entry.path != path {
            *entry = Entry::new(path);
        }
        entry.last_pass = pass;

        // What should be running now?
        if !hovered && entry.running.as_ref().is_some_and(|r| r.looping) {
            entry.running = None; // hover ended: keep the current frame held
        }
        let start_looping = if entry.failed {
            None
        } else if hovered {
            (!entry.running.as_ref().is_some_and(|r| r.looping)).then_some(true)
        } else if entry.running.is_none() && autoplay_once && !self.autoplayed.contains(id) {
            Some(false)
        } else {
            None
        };
        if let Some(looping) = start_looping
            && self.make_room(id, pass)
        {
            let ppp = ctx.pixels_per_point();
            let px = |v: f32| (v * ppp).ceil().clamp(MIN_PX, MAX_PX) as u32;
            let max = [px(rect.width()), px(rect.height())];
            if !looping {
                self.autoplayed.insert(id.to_owned());
            }
            if let Some(e) = self.entries.get_mut(id) {
                e.running = Some(Running { player: LoopPlayer::open(Path::new(path), max, looping), looping });
            }
        }

        let Some(entry) = self.entries.get_mut(id) else { return false };
        if let Some(run) = &mut entry.running {
            if let Some(image) = run.player.poll() {
                match &mut entry.tex {
                    Some(tex) => tex.set(image, TextureOptions::LINEAR),
                    None => entry.tex = Some(ctx.load_texture(format!("gif:{id}"), image, TextureOptions::LINEAR)),
                }
            }
            if run.player.failed() {
                entry.failed = true;
                entry.running = None;
            } else if run.player.finished() {
                entry.running = None;
            } else if let Some(due) = run.player.next_due() {
                ctx.request_repaint_after(due);
            }
        }

        let Some(tex) = &entry.tex else { return false };
        let [tw, th] = tex.resolution();
        let (tw, th) = (tw.max(1) as f32, th.max(1) as f32);
        let (rw, rh) = (rect.width().max(1.0), rect.height().max(1.0));
        // Center crop so the frame covers the bubble.
        let (ut, vt) = (tw / th, rw / rh);
        let (du, dv) = if ut > vt { (vt / ut, 1.0) } else { (1.0, ut / vt) };
        let uv = Rect::from_min_max(
            Pos2::new((1.0 - du) / 2.0, (1.0 - dv) / 2.0),
            Pos2::new((1.0 + du) / 2.0, (1.0 + dv) / 2.0),
        );
        painter.add(RectShape::filled(rect, radius, Color32::WHITE).with_texture(tex.id(), uv));
        true
    }

    /// Call once per frame after painting: stops the players of GIFs that were
    /// not painted this pass and trims the held textures.
    pub fn end_frame(&mut self) {
        let pass = self.pass;
        for e in self.entries.values_mut() {
            if e.last_pass != pass {
                e.running = None;
            }
        }
        if self.entries.len() > MAX_HELD {
            let mut idle: Vec<(u64, String)> = self
                .entries
                .iter()
                .filter(|(_, e)| e.last_pass != pass)
                .map(|(k, e)| (e.last_pass, k.clone()))
                .collect();
            idle.sort_unstable();
            let excess = self.entries.len() - MAX_HELD;
            for (_, k) in idle.into_iter().take(excess) {
                self.entries.remove(&k);
            }
        }
        self.pass += 1;
    }

    /// Free a player slot for `id` unless it already has one: evicts the
    /// least recently painted running player of another GIF, but never one
    /// painted this pass (that would thrash when more than
    /// [`MAX_PLAYERS`] GIFs are visible).
    fn make_room(&mut self, id: &str, pass: u64) -> bool {
        let running = self.entries.iter().filter(|(k, e)| k.as_str() != id && e.running.is_some()).count();
        if running < MAX_PLAYERS {
            return true;
        }
        let victim = self
            .entries
            .iter()
            .filter(|(k, e)| k.as_str() != id && e.running.is_some() && e.last_pass < pass)
            .min_by_key(|(_, e)| e.last_pass)
            .map(|(k, _)| k.clone());
        match victim {
            Some(k) => {
                if let Some(e) = self.entries.get_mut(&k) {
                    e.running = None;
                }
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::tests::clip;
    use eframe::egui::{LayerId, RawInput, Vec2};
    use std::time::{Duration, Instant};

    fn rect() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(64.0, 64.0))
    }

    /// One egui pass with a painter over the whole screen.
    fn frame<R>(ctx: &Context, f: impl FnOnce(&Painter) -> R) -> R {
        ctx.begin_pass(RawInput::default());
        let out = f(&ctx.layer_painter(LayerId::background()));
        ctx.end_pass().textures_delta.clear();
        out
    }

    fn pump(ctx: &Context, g: &mut GifPlayers, id: &str, path: &str, hovered: bool, once: bool) -> bool {
        let r = frame(ctx, |p| g.paint(ctx, p, rect(), 6.0, id, path, hovered, once));
        g.end_frame();
        r
    }

    fn running(g: &GifPlayers, id: &str) -> Option<bool> {
        g.entries.get(id).and_then(|e| e.running.as_ref()).map(|r| r.looping)
    }

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn autoplays_once_then_holds_and_hover_loops() {
        let Some(p) = clip("gifplayer-policy.mp4", (64, 64)) else { return };
        let path = p.to_str().unwrap();
        let ctx = Context::default();
        let mut g = GifPlayers::new();

        // Not hovered, not autoplay: nothing to show, nothing running.
        assert!(!pump(&ctx, &mut g, "a", path, false, false));
        assert_eq!(running(&g, "a"), None);

        // Autoplay once: plays a single pass (1 s clip), then holds.
        let t = Instant::now();
        until("first frame", || pump(&ctx, &mut g, "b", path, false, true));
        assert_eq!(running(&g, "b"), Some(false));
        until("one-shot end", || {
            pump(&ctx, &mut g, "b", path, false, true);
            running(&g, "b").is_none()
        });
        assert!(t.elapsed() >= Duration::from_millis(700), "ended after {:?}", t.elapsed());
        assert!(g.autoplayed.contains("b"));
        // Held frame is still painted and the player is not restarted.
        assert!(pump(&ctx, &mut g, "b", path, false, true));
        assert_eq!(running(&g, "b"), None);

        // Hover loops past the clip length, then stopping keeps the frame.
        until("hover running", || {
            pump(&ctx, &mut g, "b", path, true, true);
            running(&g, "b") == Some(true)
        });
        std::thread::sleep(Duration::from_millis(1200));
        assert!(pump(&ctx, &mut g, "b", path, true, true));
        assert_eq!(running(&g, "b"), Some(true), "looping player must not end");
        assert!(pump(&ctx, &mut g, "b", path, false, true));
        assert_eq!(running(&g, "b"), None);
        assert!(g.entries["b"].tex.is_some());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn caps_players_and_drops_unpainted_ones() {
        let Some(p) = clip("gifplayer-cap.mp4", (64, 64)) else { return };
        let path = p.to_str().unwrap();
        let ctx = Context::default();
        let mut g = GifPlayers::new();
        let ids = ["1", "2", "3", "4", "5"];

        // Five hovered at once: the cap holds and nobody thrashes.
        for _ in 0..3 {
            ctx.begin_pass(RawInput::default());
            let painter = ctx.layer_painter(LayerId::background());
            for id in ids {
                g.paint(&ctx, &painter, rect(), 6.0, id, path, true, false);
            }
            ctx.end_pass().textures_delta.clear();
            g.end_frame();
            let n = ids.iter().filter(|i| running(&g, i).is_some()).count();
            assert_eq!(n, MAX_PLAYERS);
        }
        assert!(running(&g, "5").is_none(), "newcomer must not evict a visible player");

        // Scroll away: nothing painted -> everything stops, frames stay held.
        g.end_frame();
        assert!(ids.iter().all(|i| running(&g, i).is_none()));

        // A later GIF may now take a slot, evicting nobody visible.
        until("player restart", || {
            pump(&ctx, &mut g, "5", path, true, false);
            running(&g, "5").is_some()
        });
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn unplayable_file_reports_false_and_stays_failed() {
        let p = crate::video::tests::temp("gifplayer-bad.mp4");
        std::fs::write(&p, b"nope").unwrap();
        let path = p.to_str().unwrap();
        let ctx = Context::default();
        let mut g = GifPlayers::new();
        until("failure noticed", || {
            assert!(!pump(&ctx, &mut g, "x", path, true, true));
            g.entries["x"].failed
        });
        assert_eq!(running(&g, "x"), None);
        pump(&ctx, &mut g, "x", path, true, true);
        assert_eq!(running(&g, "x"), None, "failed GIF must not be retried every frame");
        let _ = std::fs::remove_file(p);
    }
}
