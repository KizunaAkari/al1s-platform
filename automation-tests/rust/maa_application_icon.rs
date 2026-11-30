use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use image::{ImageFormat, Rgb, RgbImage};

use super::*;

fn encode(format: ImageFormat, width: u32, height: u32) -> Vec<u8> {
    let image = RgbImage::from_pixel(width, height, Rgb([64, 64, 64]));
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

#[test]
fn first_party_icon_file_types_render_like_python_on_solid_inputs() {
    for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
        let payload = encode(format, 320, 160);
        let rust = normalize(&payload).unwrap();
        assert_eq!(normalize(&payload).unwrap(), rust);
        assert!(rust.len() <= MAX_ICON_BYTES);
        let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
        let mut process=Command::new(python)
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .args(["-c","import sys; from al1s.maa.application_icon import normalize_icon; sys.stdout.buffer.write(normalize_icon(sys.stdin.buffer.read()))"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        process.stdin.take().unwrap().write_all(&payload).unwrap();
        let output = process.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let decode = |bytes: &[u8]| {
            image::load_from_memory_with_format(bytes, ImageFormat::Png)
                .unwrap()
                .into_rgba8()
        };
        let raster = decode(&rust);
        assert_eq!(raster.dimensions(), (96, 96));
        assert_eq!(raster.get_pixel(48, 5).0, [0, 0, 0, 0]);
        assert_eq!(raster.get_pixel(48, 48).0, [64, 64, 64, 255]);
        assert_eq!(raster, decode(&output.stdout));
    }
}

#[test]
fn rejected_icon_inputs_keep_the_size_and_decode_error_contracts() {
    for payload in [Vec::new(), vec![0; MAX_UPLOAD_BYTES + 1]] {
        assert!(matches!(
            normalize(&payload),
            Err(Error::Domain {
                status: 413,
                code: "application_icon_size",
                ..
            })
        ));
    }
    for payload in [
        b"not an icon".to_vec(),
        encode(ImageFormat::Png, 2200, 2200),
    ] {
        assert!(matches!(
            normalize(&payload),
            Err(Error::Domain {
                status: 422,
                code: "application_icon_invalid",
                ..
            })
        ));
    }
}
