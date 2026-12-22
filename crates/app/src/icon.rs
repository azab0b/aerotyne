//! Tray icon, drawn for each size a panel may ask for so that nothing is ever scaled.
use model::Battery;
use tiny_skia::{
    Color, FillRule, LineCap, Paint, Path, PathBuilder, Pixmap, PremultipliedColorU8, Rect, Stroke, Transform,
};

/// 22 and 24 are Plasma's and GNOME's sizes; the rest covers fractional and double scaling.
const SIZES: [u32; 8] = [16, 22, 24, 28, 32, 44, 48, 64];

pub struct Look {
    pub glyph: Glyph,
    pub connected: bool,
    pub battery: Option<Battery>,
    pub low_at: u8,
    pub dark_panel: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Glyph {
    Buds,
    Headset,
}

pub fn render(look: &Look) -> Vec<ksni::Icon> {
    SIZES
        .iter()
        .filter_map(|&size| {
            let pixmap = draw(look, size)?;
            let argb = |p: &PremultipliedColorU8| {
                let c = p.demultiply();
                [c.alpha(), c.red(), c.green(), c.blue()]
            };
            let data = pixmap.pixels().iter().flat_map(argb).collect();
            Some(ksni::Icon { width: size as i32, height: size as i32, data })
        })
        .collect()
}

fn draw(look: &Look, size: u32) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(size, size)?;
    let s = size as f32;
    let ink = if look.dark_panel { Color::from_rgba8(252, 252, 252, 255) } else { Color::from_rgba8(35, 38, 41, 255) };
    let paint = |colour: Color, alpha: f32| {
        let mut colour = colour;
        colour.set_alpha(alpha);
        let mut paint = Paint { anti_alias: true, ..Default::default() };
        paint.set_color(colour);
        paint
    };

    // The bar sits on whole pixels, the glyph gets the room above it.
    let bar = look.battery.filter(|_| look.connected);
    let bar_height = (s / 8.0).round().max(2.0);
    let room = if bar.is_some() { s - bar_height - (s / 16.0).round().max(1.0) } else { s };
    let alpha = if look.connected { 1.0 } else { 0.5 };
    let scale = room / 16.0;
    let to = Transform::from_row(scale, 0.0, 0.0, scale, ((s - room) / 2.0).round(), 0.0);
    match look.glyph {
        Glyph::Buds => {
            pixmap.fill_path(&buds()?, &paint(ink, alpha), FillRule::Winding, to, None);
        }
        Glyph::Headset => {
            // One mask for band and cups, so half-transparent parts do not add up where they meet.
            let mut mask = Pixmap::new(size, size)?;
            let stroke = Stroke { width: 1.6, line_cap: LineCap::Butt, ..Default::default() };
            mask.stroke_path(&band()?, &paint(ink, 1.0), &stroke, to, None);
            mask.fill_path(&cups()?, &paint(ink, 1.0), FillRule::Winding, to, None);
            let fade = tiny_skia::PixmapPaint { opacity: alpha, ..Default::default() };
            pixmap.draw_pixmap(0, 0, mask.as_ref(), &fade, Transform::identity(), None);
        }
    }

    if let Some(battery) = bar {
        let margin = (s / 16.0).round();
        let (top, width) = (s - bar_height, s - 2.0 * margin);
        let filled = (width * f32::from(battery.level.min(100)) / 100.0).round().max(1.0);
        let colour = if battery.charging {
            Color::from_rgba8(48, 200, 90, 255)
        } else if battery.level <= look.low_at {
            Color::from_rgba8(255, 69, 58, 255)
        } else {
            ink
        };
        let track = Rect::from_xywh(margin, top, width, bar_height)?;
        let fill = Rect::from_xywh(margin, top, filled, bar_height)?;
        pixmap.fill_rect(track, &paint(ink, 0.3), Transform::identity(), None);
        pixmap.fill_rect(fill, &paint(colour, 1.0), Transform::identity(), None);
    }
    Some(pixmap)
}

/// Shapes live on a 16 by 16 grid.
fn buds() -> Option<Path> {
    let mut b = PathBuilder::new();
    for (head, stem) in [(3.6, 4.6), (12.4, 9.1)] {
        b.push_circle(head, 4.5, 3.5);
        rounded(&mut b, stem, 3.0, 2.3, 12.2, 1.1);
    }
    b.finish()
}

fn band() -> Option<Path> {
    let mut b = PathBuilder::new();
    b.move_to(3.0, 9.5);
    b.line_to(3.0, 7.0);
    b.cubic_to(3.0, 0.4, 13.0, 0.4, 13.0, 7.0);
    b.line_to(13.0, 9.5);
    b.finish()
}

fn cups() -> Option<Path> {
    let mut b = PathBuilder::new();
    rounded(&mut b, 1.0, 7.4, 4.6, 8.0, 2.0);
    rounded(&mut b, 10.4, 7.4, 4.6, 8.0, 2.0);
    b.finish()
}

/// Same winding as `push_circle`, so overlapping shapes join.
fn rounded(b: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, r: f32) {
    let (right, bottom) = (x + w, y + h);
    b.move_to(x + r, y);
    b.line_to(right - r, y);
    b.quad_to(right, y, right, y + r);
    b.line_to(right, bottom - r);
    b.quad_to(right, bottom, right - r, bottom);
    b.line_to(x + r, bottom);
    b.quad_to(x, bottom, x, bottom - r);
    b.line_to(x, y + r);
    b.quad_to(x, y, x + r, y);
    b.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(level: u8, charging: bool, dark_panel: bool) -> Look {
        Look { glyph: Glyph::Buds, connected: true, battery: Some(Battery { level, charging }), low_at: 20, dark_panel }
    }

    fn pixel(icon: &ksni::Icon, x: i32, y: i32) -> [u8; 4] {
        let at = ((y * icon.width + x) * 4) as usize;
        icon.data[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn bar_shows_level_and_colour() {
        for icon in render(&look(50, false, true)) {
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
            let y = icon.height - 1;
            assert_eq!(pixel(&icon, icon.width / 4, y), [255, 252, 252, 252], "{}", icon.width);
            assert!(pixel(&icon, icon.width * 3 / 4, y)[0] < 100);
        }
        let red = &render(&look(10, false, false))[1];
        assert_eq!(pixel(red, 1, 21), [255, 255, 69, 58]);
        let green = &render(&look(10, true, false))[1];
        assert_eq!(pixel(green, 1, 21), [255, 48, 200, 90]);
    }

    /// `LP_ICON_SHEET=/dir cargo test icon_sheet -- --ignored` writes raw RGBA to look at.
    #[test]
    #[ignore]
    fn icon_sheet() {
        let dir = std::path::PathBuf::from(std::env::var("LP_ICON_SHEET").unwrap());
        for (dark, panel) in [(true, "dark"), (false, "light")] {
            for (glyph, kind) in [(Glyph::Buds, "buds"), (Glyph::Headset, "max")] {
                for (name, connected, level, charging) in
                    [("full", true, 90, false), ("low", true, 15, false), ("charge", true, 40, true), ("off", false, 0, false)]
                {
                    let l = Look { glyph, connected, ..look(level, charging, dark) };
                    for icon in render(&l) {
                        let mut rgba = icon.data.clone();
                        rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.rotate_left(1));
                        std::fs::write(dir.join(format!("{panel}_{kind}_{name}_{}.rgba", icon.width)), rgba).unwrap();
                    }
                }
            }
        }
    }
}
