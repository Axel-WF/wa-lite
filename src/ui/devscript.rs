//! Debug-build-only UI driver for automated visual checks: never compiled into release builds.
//!
//! Set `WA_LITE_UI_SCRIPT=<file>` and run `wa-lite.exe --offline`. The window moves off-screen
//! (nothing shows on the desktop) and commands appended to the file run in order, one per
//! frame. Input is synthesized as egui events inside this process; nothing touches OS input.
//!
//! Commands (coordinates in egui points, window-relative):
//!   size <w> <h>          resize the window
//!   open <jid>            open a chat as if clicked in the list
//!   move <x> <y>          hover
//!   click <x> <y>         left click        rclick <x> <y>   right click
//!   scroll <x> <y> <dy>   wheel; dy > 0 scrolls up (content moves down), in points
//!   type <text…>          text input        key <Name>       e.g. Enter, Escape, ArrowDown
//!   wait <ms>             pause             shot <file.png>  save a screenshot
//!   attach <path>         drop a file on the window (starts/extends the attachment preview)
//!   hover <path> | unhover  show / hide the drag-over state
//!   maximize | restore    maximize / restore the window (never takes focus)
//!   quit                  close the app

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Event, Modifiers, PointerButton, Pos2, RawInput, Vec2};

/// A file "dropped" by the `attach` command.
#[derive(Debug)]
struct FakeDrop(PathBuf);

impl egui::DroppedFile for FakeDrop {
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

pub enum DevAction {
    Open(String),
}

pub struct DevScript {
    path: PathBuf,
    offset: u64,
    queue: VecDeque<String>,
    wait_until: Option<Instant>,
    inject: Vec<Event>,
    /// Button releases go out on the frame after the press.
    release: Vec<Event>,
    parked: bool,
    /// Files "dropped" on the window by `attach`, delivered with the next frame.
    dropped: Vec<PathBuf>,
    /// A file "dragged over" the window until `unhover`.
    hovering: Option<PathBuf>,
}

const POLL: Duration = Duration::from_millis(150);

impl DevScript {
    pub fn from_env() -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("WA_LITE_UI_SCRIPT")?);
        Some(Self {
            path,
            offset: 0,
            queue: VecDeque::new(),
            wait_until: None,
            inject: Vec::new(),
            release: Vec::new(),
            parked: false,
            dropped: Vec::new(),
            hovering: None,
        })
    }

    fn poll_file(&mut self) {
        let Ok(mut f) = std::fs::File::open(&self.path) else { return };
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = String::new();
        if f.read_to_string(&mut buf).is_err() {
            return;
        }
        // Only consume complete lines.
        let Some(end) = buf.rfind('\n') else { return };
        self.offset += end as u64 + 1;
        self.queue.extend(buf[..end].lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned));
    }

    /// Run due commands. Call once per pass from `App::logic`.
    pub fn tick(&mut self, ctx: &egui::Context) -> Option<DevAction> {
        ctx.request_repaint_after(POLL);
        if !self.parked {
            self.parked = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(-12000.0, -12000.0)));
        }
        self.inject.append(&mut self.release);
        if self.wait_until.is_some_and(|t| Instant::now() < t) {
            return None;
        }
        self.wait_until = None;
        if self.queue.is_empty() {
            self.poll_file();
        }
        let line = self.queue.pop_front()?;
        let mut it = line.split_whitespace();
        let cmd = it.next().unwrap_or_default();
        let args: Vec<&str> = it.collect();
        let num = |i: usize| args.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
        let pos = Pos2::new(num(0), num(1));
        match cmd {
            "size" => ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(num(0), num(1)))),
            "open" => return args.first().map(|j| DevAction::Open((*j).to_owned())),
            "move" => self.inject.push(Event::PointerMoved(pos)),
            "click" | "rclick" => {
                let button = if cmd == "click" { PointerButton::Primary } else { PointerButton::Secondary };
                let ev = |pressed| Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE };
                self.inject.push(Event::PointerMoved(pos));
                self.inject.push(ev(true));
                self.release.push(ev(false));
            }
            "scroll" => {
                self.inject.push(Event::PointerMoved(pos));
                self.inject.push(Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, num(2)),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: Modifiers::NONE,
                });
            }
            "type" => self.inject.push(Event::Text(line[4..].trim_start().to_owned())),
            "key" => {
                if let Some(key) = args.first().and_then(|n| egui::Key::from_name(n)) {
                    let ev = |pressed| Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    };
                    self.inject.push(ev(true));
                    self.release.push(ev(false));
                }
            }
            "wait" => self.wait_until = Some(Instant::now() + Duration::from_millis(num(0) as u64)),
            // eframe's GL readback panics on a zero-size framebuffer (e.g. minimized window).
            "shot" if ctx.content_rect().area() < 1.0 => log::warn!("devscript: window has no area, shot skipped"),
            "shot" => {
                let out = PathBuf::from(line[4..].trim());
                ctx.request_screenshot(move |img| {
                    let [w, h] = img.resolution();
                    let rgba: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
                    if let Err(e) = image::save_buffer(&out, &rgba, w as u32, h as u32, image::ColorType::Rgba8) {
                        log::error!("devscript: cannot save {}: {e}", out.display());
                    }
                });
            }
            "attach" => self.dropped.push(PathBuf::from(line[6..].trim())),
            "hover" => self.hovering = Some(PathBuf::from(line[5..].trim())),
            "unhover" => self.hovering = None,
            "maximize" | "restore" => {
                // The off-screen window becomes visible while maximized: make sure it can
                // never be activated, so the user's focus stays where it is.
                crate::window_frame::never_activate();
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(cmd == "maximize"));
            }
            "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            other => log::warn!("devscript: unknown command {other:?}"),
        }
        None
    }

    /// Feed synthesized events into this pass. Call from `App::raw_input_hook`.
    pub fn inject(&mut self, raw: &mut RawInput) {
        raw.events.append(&mut self.inject);
        raw.dropped_files.extend(self.dropped.drain(..).map(|path| std::sync::Arc::new(FakeDrop(path)) as std::sync::Arc<dyn egui::DroppedFile + Send + Sync>));
        if let Some(path) = &self.hovering {
            raw.hovered_files = vec![egui::HoveredFile { path: Some(path.clone()), mime: String::new() }];
        }
    }
}
