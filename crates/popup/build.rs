//! Compiles the card and shrinks the device artwork to twice its size on the card, so the popup
//! has little to decode at startup.
use image::{Rgba32FImage, RgbaImage, imageops};
use std::{env, error::Error, fs, path::Path};

/// Twice the logical box in popup.slint, enough for any output scale up to 2.
const BOX: f32 = 260.0;

fn main() -> Result<(), Box<dyn Error>> {
    slint_build::compile("ui/popup.slint")?;

    let assets = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("../../assets/devices");
    let out = Path::new(&env::var("OUT_DIR")?).join("art");
    fs::create_dir_all(&out)?;
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", assets.display());
    for entry in fs::read_dir(&assets)? {
        let path = entry?.path();
        let name = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        // Stored premultiplied: that is what both the resampling and the renderer want.
        let art = match path.extension().and_then(|e| e.to_str()) {
            Some("png") if name.ends_with("_buds") || name.ends_with("_case") => {
                shrink(&image::open(&path)?.to_rgba32f())
            }
            Some("svg") => rasterise(&fs::read(&path)?)?,
            _ => continue,
        };
        art.save(out.join(name + ".png"))?;
    }
    Ok(())
}

fn shrink(img: &Rgba32FImage) -> RgbaImage {
    let mut img = img.clone();
    for p in img.pixels_mut() {
        let a = p[3];
        p.0 = [p[0] * a, p[1] * a, p[2] * a, a];
    }
    let (w, h) = img.dimensions();
    let k = (BOX / w.max(h) as f32).min(1.0);
    let size = |v: u32| ((v as f32 * k).round() as u32).max(1);
    let small = imageops::resize(&img, size(w), size(h), imageops::FilterType::Lanczos3);
    RgbaImage::from_fn(small.width(), small.height(), |x, y| {
        let p = small.get_pixel(x, y);
        let a = p[3].clamp(0.0, 1.0);
        let c = |v: f32| (v.clamp(0.0, a) * 255.0).round() as u8;
        image::Rgba([c(p[0]), c(p[1]), c(p[2]), c(a)])
    })
}

fn rasterise(svg: &[u8]) -> Result<RgbaImage, Box<dyn Error>> {
    use resvg::{tiny_skia, usvg};
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default())?;
    let k = BOX / tree.size().width().max(tree.size().height());
    let (w, h) = (
        (tree.size().width() * k).ceil() as u32,
        (tree.size().height() * k).ceil() as u32,
    );
    let mut map = tiny_skia::Pixmap::new(w, h).ok_or("empty svg")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(k, k),
        &mut map.as_mut(),
    );
    RgbaImage::from_raw(w, h, map.take()).ok_or_else(|| "bad pixmap".into())
}
