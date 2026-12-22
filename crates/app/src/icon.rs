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
    at_every_size(|size| draw(look, size))
}

/// A heart above the number; a dash while there is no reading.
pub fn render_pulse(bpm: Option<u8>, dark_panel: bool) -> Vec<ksni::Icon> {
    at_every_size(|size| draw_pulse(bpm, dark_panel, size))
}

fn at_every_size(draw: impl Fn(u32) -> Option<Pixmap>) -> Vec<ksni::Icon> {
    SIZES
        .iter()
        .filter_map(|&size| {
            let pixmap = draw(size)?;
            let argb = |p: &PremultipliedColorU8| {
                let c = p.demultiply();
                [c.alpha(), c.red(), c.green(), c.blue()]
            };
            let data = pixmap.pixels().iter().flat_map(argb).collect();
            Some(ksni::Icon { width: size as i32, height: size as i32, data })
        })
        .collect()
}

fn ink(dark_panel: bool) -> Color {
    if dark_panel { Color::from_rgba8(252, 252, 252, 255) } else { Color::from_rgba8(35, 38, 41, 255) }
}

fn draw_pulse(bpm: Option<u8>, dark_panel: bool, size: u32) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(size, size)?;
    let s = size as f32;
    let solid = |colour| {
        let mut paint = Paint { anti_alias: true, ..Default::default() };
        paint.set_color(colour);
        paint
    };
    let pink = if dark_panel { Color::from_rgba8(255, 95, 130, 255) } else { Color::from_rgba8(224, 36, 84, 255) };
    // The heart is 10 by 9 units.
    let heart_height = (s * 0.36).round();
    let unit = heart_height / 9.0;
    let to = Transform::from_row(unit, 0.0, 0.0, unit, s / 2.0 - 5.0 * unit, 0.0);
    pixmap.fill_path(&heart()?, &solid(pink), FillRule::Winding, to, None);

    // Digits stand on whole pixels; three of them fill the width.
    let text = bpm.map_or_else(|| "-".into(), |b| b.to_string());
    let line = (s / 12.0).round().max(1.0);
    let gap = (s / 16.0).round().max(1.0);
    let width = ((s - 2.0 * gap) / 3.0).floor();
    let top = heart_height + gap;
    let height = s - top;
    let count = text.len() as f32;
    let mut x = ((s - count * width - (count - 1.0) * gap) / 2.0).round();
    let middle = ((height - line) / 2.0).round();
    for c in text.chars() {
        // Segments: top, middle, bottom, then upper left, upper right, lower left, lower right.
        let on = match c {
            '0' => 0b1011111,
            '1' => 0b0000101,
            '2' => 0b1110110,
            '3' => 0b1110101,
            '4' => 0b0101101,
            '5' => 0b1111001,
            '6' => 0b1111011,
            '7' => 0b1000101,
            '8' => 0b1111111,
            '9' => 0b1111101,
            _ => 0b0100000,
        };
        let right = width - line;
        let segments = [
            (0.0, 0.0, width, line),
            (0.0, middle, width, line),
            (0.0, height - line, width, line),
            (0.0, 0.0, line, middle + line),
            (right, 0.0, line, middle + line),
            (0.0, middle, line, height - middle),
            (right, middle, line, height - middle),
        ];
        for (i, (dx, dy, w, h)) in segments.into_iter().enumerate() {
            if on >> (6 - i) & 1 == 1 {
                let bar = Rect::from_xywh(x + dx, top + dy, w, h)?;
                pixmap.fill_rect(bar, &solid(ink(dark_panel)), Transform::identity(), None);
            }
        }
        x += width + gap;
    }
    Some(pixmap)
}

fn heart() -> Option<Path> {
    let mut b = PathBuilder::new();
    b.move_to(5.0, 9.0);
    b.cubic_to(1.8, 6.6, 0.0, 5.0, 0.0, 2.7);
    b.cubic_to(0.0, 1.1, 1.2, 0.0, 2.6, 0.0);
    b.cubic_to(3.6, 0.0, 4.5, 0.5, 5.0, 1.4);
    b.cubic_to(5.5, 0.5, 6.4, 0.0, 7.4, 0.0);
    b.cubic_to(8.8, 0.0, 10.0, 1.1, 10.0, 2.7);
    b.cubic_to(10.0, 5.0, 8.2, 6.6, 5.0, 9.0);
    b.close();
    b.finish()
}

fn draw(look: &Look, size: u32) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(size, size)?;
    let s = size as f32;
    let ink = ink(look.dark_panel);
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

    #[test]
    fn pulse_digits_differ_and_fit() {
        let icons: Vec<_> = (0..=9).map(|d| render_pulse(Some(100 + d), true)).collect();
        for size in 0..SIZES.len() {
            for a in 0..10 {
                for b in 0..a {
                    assert_ne!(icons[a][size].data, icons[b][size].data, "{a} and {b} at {}", SIZES[size]);
                }
            }
        }
        assert_ne!(render_pulse(None, true)[1].data, render_pulse(Some(72), true)[1].data);
    }

    /// `LP_ICON_SHEET=/dir cargo test icon_sheet -- --ignored` writes raw RGBA to look at.
    #[test]
    #[ignore]
    fn icon_sheet() {
        let dir = std::path::PathBuf::from(std::env::var("LP_ICON_SHEET").unwrap());
        for (dark, panel) in [(true, "dark"), (false, "light")] {
            for bpm in [None, Some(58), Some(72), Some(134), Some(196)] {
                for icon in render_pulse(bpm, dark) {
                    let mut rgba = icon.data.clone();
                    rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.rotate_left(1));
                    let name = format!("{panel}_pulse_{}_{}.rgba", bpm.unwrap_or(0), icon.width);
                    std::fs::write(dir.join(name), rgba).unwrap();
                }
            }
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
