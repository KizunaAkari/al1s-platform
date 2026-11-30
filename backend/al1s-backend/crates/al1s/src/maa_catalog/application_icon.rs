use std::io::Cursor;

use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, Limits, RgbaImage,
    codecs::png::PngEncoder,
    imageops::{FilterType, replace, resize},
};

use super::Error;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_application_icon.rs"]
mod tests;

pub(crate) const MAX_UPLOAD_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const UPLOAD_SIZE: Error =
    Error::maa(413, "application_icon_size", "图标文件不得超过 2 MiB");
const INVALID: Error = Error::maa(422, "application_icon_invalid", "无法识别或处理该图标图片");
const ICON_SIZE: u32 = 96;
const MAX_SOURCE_PIXELS: u32 = 4_000_000;
const MAX_ICON_BYTES: usize = 65_536;

pub(crate) fn normalize(payload: &[u8]) -> Result<Vec<u8>, Error> {
    if payload.is_empty() || payload.len() > MAX_UPLOAD_BYTES {
        return Err(UPLOAD_SIZE);
    }
    let mut reader = ImageReader::new(Cursor::new(payload))
        .with_guessed_format()
        .map_err(|_| INVALID)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_PIXELS);
    limits.max_image_height = Some(MAX_SOURCE_PIXELS);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|_| INVALID)?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > u64::from(MAX_SOURCE_PIXELS)
    {
        return Err(INVALID);
    }
    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|_| INVALID)?
        .into_rgba8();
    if width > ICON_SIZE || height > ICON_SIZE {
        let longest = width.max(height);
        let fit = |side| {
            ((u64::from(side) * u64::from(ICON_SIZE) + u64::from(longest / 2)) / u64::from(longest))
                .max(1) as u32
        };
        for pixel in image.pixels_mut() {
            let alpha = u16::from(pixel[3]);
            for color in &mut pixel.0[..3] {
                *color = ((u16::from(*color) * alpha + 127) / 255) as u8;
            }
        }
        image = resize(&image, fit(width), fit(height), FilterType::Lanczos3);
        for pixel in image.pixels_mut() {
            let alpha = u16::from(pixel[3]);
            if alpha != 0 {
                for color in &mut pixel.0[..3] {
                    *color = ((u16::from(*color) * 255) / alpha).min(255) as u8;
                }
            }
        }
    }
    for pixel in image.pixels_mut().filter(|pixel| pixel[3] == 0) {
        pixel.0 = [0; 4];
    }
    let mut canvas = RgbaImage::new(ICON_SIZE, ICON_SIZE);
    replace(
        &mut canvas,
        &image,
        i64::from((ICON_SIZE - image.width()) / 2),
        i64::from((ICON_SIZE - image.height()) / 2),
    );
    let mut encoded = Vec::new();
    PngEncoder::new(&mut encoded)
        .write_image(
            canvas.as_raw(),
            ICON_SIZE,
            ICON_SIZE,
            ExtendedColorType::Rgba8,
        )
        .map_err(|_| INVALID)?;
    if encoded.len() > MAX_ICON_BYTES {
        return Err(INVALID);
    }
    Ok(encoded)
}
