//! Device artwork, resampled once to the exact pixels it covers: sharp at any scale factor and
//! nothing to scale while painting.
use image::{RgbaImage, imageops};
use model::Model;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    /// Buds or headset.
    Worn,
    Case,
}

macro_rules! art {
    ($name:literal, $part:literal) => {
        include_bytes!(concat!("../../../assets/devices/airpods_", $name, "_", $part, ".png"))
    };
}
macro_rules! buds {
    ($name:literal) => { art!($name, "buds") };
}
macro_rules! case {
    ($name:literal) => { art!($name, "case") };
}

fn png(model: Model, part: Part) -> &'static [u8] {
    if part == Part::Case {
        return match model {
            Model::AirPods1 => case!("1"),
            Model::AirPods2 => case!("2"),
            Model::AirPods3 => case!("3"),
            // The same file twice; one copy in the binary is enough.
            Model::AirPods4 | Model::AirPods4Anc => case!("4"),
            Model::AirPodsPro => case!("pro_1"),
            Model::AirPodsPro2 | Model::AirPodsPro2UsbC => case!("pro_2"),
            Model::AirPodsPro3 | Model::Unknown | Model::AirPodsMax | Model::AirPodsMaxUsbC => case!("pro_3"),
        };
    }
    match model {
        Model::AirPods1 => buds!("1"),
        Model::AirPods2 => buds!("2"),
        Model::AirPods3 => buds!("3"),
        Model::AirPods4 => buds!("4"),
        Model::AirPods4Anc => buds!("4_anc"),
        Model::AirPodsPro => buds!("pro_1"),
        Model::AirPodsPro2 | Model::AirPodsPro2UsbC => buds!("pro_2"),
        Model::AirPodsPro3 | Model::Unknown => buds!("pro_3"),
        // assets/devices/airpods_max.svg rendered at twice the size it is shown at.
        Model::AirPodsMax | Model::AirPodsMaxUsbC => include_bytes!("../assets/airpods_max.png"),
    }
}

#[derive(Default)]
pub struct Art(HashMap<(Model, Part, u32, u32), Image>);

impl Art {
    /// Fits the model's picture into `w` x `h` physical pixels.
    pub fn get(&mut self, model: Model, part: Part, w: u32, h: u32) -> Image {
        // Three pictures per device and scale factor; a new Wayland window starts out at factor 1.
        if self.0.len() > 32 {
            self.0.clear();
        }
        self.0.entry((model, part, w, h)).or_insert_with(|| {
            render(png(model, part), w, h).unwrap_or_else(|e| {
                log::warn!("artwork for {model:?}: {e}");
                Image::default()
            })
        }).clone()
    }
}

fn render(png: &[u8], w: u32, h: u32) -> image::ImageResult<Image> {
    let mut img = image::load_from_memory_with_format(png, image::ImageFormat::Png)?.into_rgba8();
    // Resample premultiplied, or transparent pixels bleed their colour into the edges.
    for p in img.pixels_mut() {
        let a = u16::from(p[3]);
        for c in &mut p.0[..3] {
            *c = ((u16::from(*c) * a + 127) / 255) as u8;
        }
    }
    let k = (w as f32 / img.width() as f32).min(h as f32 / img.height() as f32);
    let size = |v: u32| ((v as f32 * k).round() as u32).max(1);
    let mut out: RgbaImage =
        imageops::resize(&img, size(img.width()), size(img.height()), imageops::FilterType::CatmullRom);
    for p in out.pixels_mut() {
        // The filter overshoots a little; colour may not exceed alpha.
        let a = p[3];
        p.0[..3].iter_mut().for_each(|c| *c = (*c).min(a));
    }
    let (w, h) = out.dimensions();
    Ok(Image::from_rgba8_premultiplied(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(out.as_raw(), w, h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_fits_its_box() {
        use Model::*;
        let mut art = Art::default();
        for m in [Unknown, AirPods1, AirPods2, AirPods3, AirPods4, AirPods4Anc, AirPodsPro, AirPodsPro2,
            AirPodsPro2UsbC, AirPodsPro3, AirPodsMax, AirPodsMaxUsbC] {
            for part in [Part::Worn, Part::Case] {
                let s = art.get(m, part, 263, 238).size();
                assert!(s.width <= 263 && s.height <= 238 && (s.width == 263 || s.height == 238), "{m:?} {s:?}");
            }
        }
    }
}
