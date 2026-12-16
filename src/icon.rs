//! Generated app icon (no asset files). Owner: shell agent.

use eframe::egui;

const SIZE: u32 = 64;
/// #25D366
const GREEN: [f32; 3] = [37.0, 211.0, 102.0];
const WHITE: [f32; 3] = [255.0, 255.0, 255.0];
const DISK_RADIUS: f32 = 30.0;
const RING_OUTER: f32 = 20.0;
const RING_INNER: f32 = 14.0;

/// Pixel coverage of a hard edge at signed distance `edge` (positive = inside), antialiased.
fn coverage(edge: f32) -> f32 {
    (edge + 0.5).clamp(0.0, 1.0)
}

/// Green disc with a centred white ring, straight (non-premultiplied) alpha.
fn rgba() -> Vec<u8> {
    let c = SIZE as f32 / 2.0;
    let mut out = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
            let disk = coverage(DISK_RADIUS - d);
            let ring = coverage(RING_OUTER - d) * coverage(d - RING_INNER);
            for ch in 0..3 {
                out.push((GREEN[ch] * (1.0 - ring) + WHITE[ch] * ring).round() as u8);
            }
            out.push((disk * 255.0).round() as u8);
        }
    }
    out
}

pub fn icon_data() -> egui::IconData {
    egui::IconData { rgba: rgba(), width: SIZE, height: SIZE }
}

pub fn tray_icon() -> tray_icon::Icon {
    tray_icon::Icon::from_rgba(rgba(), SIZE, SIZE).expect("generated icon has valid dimensions")
}

/// Write the icon PNG to `paths::icon_png()` if missing (toasts + AUMID use it).
pub fn write_png() -> anyhow::Result<()> {
    let path = crate::paths::icon_png();
    if path.exists() {
        return Ok(());
    }
    image::save_buffer(&path, &rgba(), SIZE, SIZE, image::ColorType::Rgba8)?;
    Ok(())
}
