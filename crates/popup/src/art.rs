//! Device artwork, scaled to exact device pixels.
use image::{ImageFormat, RgbaImage, imageops};
use model::Model;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Art {
    Buds(Model),
    Case(Model),
    Max,
}

/// Logical size of the square each picture is fitted into.
const BOX: f32 = 130.0;

macro_rules! art {
    ($($name:expr),+) => {
        include_bytes!(concat!(env!("OUT_DIR"), "/art/", $($name,)+ ".png")).as_slice()
    };
}

macro_rules! by_model {
    ($model:expr, $part:literal) => {
        match $model {
            Model::AirPods1 => art!("airpods_1_", $part),
            Model::AirPods2 => art!("airpods_2_", $part),
            Model::AirPods3 => art!("airpods_3_", $part),
            // Same pictures with and without noise cancelling.
            Model::AirPods4 | Model::AirPods4Anc => art!("airpods_4_", $part),
            Model::AirPodsPro => art!("airpods_pro_1_", $part),
            Model::AirPodsPro2 | Model::AirPodsPro2UsbC => art!("airpods_pro_2_", $part),
            Model::AirPodsPro3 | Model::Unknown | Model::AirPodsMax | Model::AirPodsMaxUsbC => {
                art!("airpods_pro_3_", $part)
            }
        }
    };
}

impl Art {
    fn bytes(self) -> &'static [u8] {
        match self {
            Art::Buds(m) => by_model!(m, "buds"),
            Art::Case(m) => by_model!(m, "case"),
            Art::Max => art!("airpods_max"),
        }
    }

    /// Premultiplied pixels for an output scale.
    pub fn load(self, scale: f32) -> SharedPixelBuffer<Rgba8Pixel> {
        // Embedded by build.rs, so failing to decode is not something a user can run into.
        let img = image::load_from_memory_with_format(self.bytes(), ImageFormat::Png)
            .map(|i| i.into_rgba8())
            .unwrap_or_else(|_| RgbaImage::new(1, 1));
        let k = BOX * scale / img.width().max(img.height()) as f32;
        let size = |v: u32| ((v as f32 * k).round() as u32).max(1);
        let mut img = imageops::resize(
            &img,
            size(img.width()),
            size(img.height()),
            imageops::FilterType::CatmullRom,
        );
        // The filter overshoots at edges; premultiplied colour must not exceed alpha.
        for p in img.pixels_mut() {
            let a = p[3];
            p.0 = p.0.map(|c| c.min(a));
        }
        SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height())
    }
}

pub fn to_slint(pixels: SharedPixelBuffer<Rgba8Pixel>) -> Image {
    Image::from_rgba8_premultiplied(pixels)
}
