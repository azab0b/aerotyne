//! Renders every popup state to PNG: `shots <dir> [scale]`. With `json`, prints the samples as
//! popup input instead, one per line.
use image::{Rgba, RgbaImage};
use aerotyne_popup::shots;
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| ".".into());
    if dir == "json" {
        for (_, notice, device) in shots::samples() {
            println!("{}", serde_json::to_string(&(notice, device))?);
        }
        return Ok(());
    }
    let scale = args.next().map_or(Ok(1.25), |s| s.parse())?;
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    for shot in shots::render(scale)? {
        let (w, h) = shot.size;
        // Over a mid grey blue, to judge the edge and the shadow.
        let img = RgbaImage::from_fn(w, h, |x, y| {
            let i = ((y * w + x) * 4) as usize;
            let p = &shot.pixels[i..i + 4];
            let over = |c: u8, bg: u32| (c as u32 + bg * (255 - p[3] as u32) / 255) as u8;
            Rgba([over(p[0], 88), over(p[1], 104), over(p[2], 128), 255])
        });
        img.save(dir.join(format!("popup-{}.png", shot.name)))?;
    }
    Ok(())
}
