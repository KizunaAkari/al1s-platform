use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};

use super::*;

const ORIENTATION_6: [u8; 26] = [
    b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
];

fn decode_rgb(bytes: &[u8]) -> RgbImage {
    image::load_from_memory_with_format(bytes, ImageFormat::Png)
        .unwrap()
        .into_rgb8()
}

fn pillow(body: &[u8]) -> Vec<u8> {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut process = Command::new(python)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c", "import sys; from al1s.lineup.images import normalize_image; sys.stdout.buffer.write(normalize_image(sys.stdin.buffer.read())[0])"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    process.stdin.take().unwrap().write_all(body).unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn png_and_jpeg_normalization_preserve_pillow_pixels_and_orientation() {
    let mut png = Vec::new();
    let mut png_codec = PngEncoder::new(&mut png);
    png_codec.set_exif_metadata(ORIENTATION_6.to_vec()).unwrap();
    png_codec
        .write_image(
            &[10, 20, 30, 0, 20, 30, 40, 255],
            2,
            1,
            ExtendedColorType::Rgba8,
        )
        .unwrap();
    let mut jpeg = Vec::new();
    let mut jpeg_codec = JpegEncoder::new_with_quality(&mut jpeg, 95);
    jpeg_codec
        .set_exif_metadata(ORIENTATION_6.to_vec())
        .unwrap();
    jpeg_codec
        .encode(&[50; 12 * 6 * 3], 12, 6, ExtendedColorType::Rgb8)
        .unwrap();
    for (bytes, expected) in [(&png, (1, 2)), (&jpeg, (6, 12))] {
        let (normalized, width, height) = normalize(bytes).unwrap();
        assert_eq!((width, height), expected);
        let rust = decode_rgb(&normalized);
        assert_eq!(rust, decode_rgb(&pillow(bytes)));
        assert_eq!(normalize(bytes).unwrap().0, normalized);
    }
    let (normalized, _, _) = normalize(&png).unwrap();
    assert_eq!(decode_rgb(&normalized).get_pixel(0, 0), &Rgb([10, 20, 30]));

    let mut gray = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut gray, 7, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Sixteen);
        let mut writer = encoder.write_header().unwrap();
        let pixels: Vec<_> = [0u16, 1, 254, 255, 256, 1024, u16::MAX]
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
    }
    assert_eq!(
        decode_rgb(&normalize(&gray).unwrap().0),
        decode_rgb(&pillow(&gray))
    );
    for (color, channels) in [
        (png::ColorType::GrayscaleAlpha, &[255u16, 0][..]),
        (png::ColorType::Rgb, &[255, 511, 65535][..]),
        (png::ColorType::Rgba, &[255, 511, 65535, 0][..]),
    ] {
        let mut sample = Vec::new();
        let mut encoder = png::Encoder::new(&mut sample, 1, 1);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Sixteen);
        let mut encoded = encoder.write_header().unwrap();
        let pixels: Vec<_> = channels
            .iter()
            .copied()
            .flat_map(u16::to_be_bytes)
            .collect();
        encoded.write_image_data(&pixels).unwrap();
        encoded.finish().unwrap();
        assert_eq!(
            decode_rgb(&normalize(&sample).unwrap().0),
            decode_rgb(&pillow(&sample)),
            "{color:?}"
        );
    }
}

#[test]
fn rejects_other_formats_excess_dimensions_and_multiple_frames() {
    let mut webp = Cursor::new(Vec::new());
    RgbImage::new(2, 1)
        .write_to(&mut webp, ImageFormat::WebP)
        .unwrap();
    let mut wide = Cursor::new(Vec::new());
    RgbImage::new(8193, 1)
        .write_to(&mut wide, ImageFormat::Png)
        .unwrap();
    let mut animation = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut animation, 2, 1);
        encoder.set_animated(2, 0).unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[1, 2]).unwrap();
        writer.write_image_data(&[3, 4]).unwrap();
        writer.finish().unwrap();
    }
    for bad in [webp.get_ref(), wide.get_ref(), &animation] {
        assert!(matches!(
            normalize(bad),
            Err(Error::Invalid("lineup_image_invalid", _))
        ));
    }
    for bad in [Vec::new(), vec![0; MAX_IMAGE_BYTES + 1]] {
        assert!(matches!(
            normalize(&bad),
            Err(Error::Invalid("lineup_image_size", _))
        ));
    }
}
