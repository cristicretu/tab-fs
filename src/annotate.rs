use crate::types::A11ySnapshot;
use anyhow::{Context, Result};
use image::{ImageFormat as ImgFmt, Rgb, RgbImage};
use std::io::Cursor;

/// Minimal 5x7 bitmap font for crisp Set-of-Marks `@eN` pills without external font dependencies.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '@' => [0b01110, 0b10001, 0b10111, 0b10101, 0b10110, 0b10000, 0b01110],
        'e' | 'E' => [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        _ => [0; 7],
    }
}

const PALETTE: [Rgb<u8>; 6] = [
    Rgb([220, 38, 38]),  // red
    Rgb([37, 99, 235]),  // blue
    Rgb([5, 150, 105]),  // emerald
    Rgb([217, 119, 6]),  // amber
    Rgb([147, 51, 234]), // violet
    Rgb([14, 116, 144]), // cyan
];

#[inline]
fn set_px(img: &mut RgbImage, x: i32, y: i32, color: Rgb<u8>) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, color);
    }
}

fn draw_rect_outline(img: &mut RgbImage, x: i32, y: i32, w: i32, h: i32, thickness: i32, color: Rgb<u8>) {
    if w <= 0 || h <= 0 {
        return;
    }
    for t in 0..thickness {
        let x0 = x + t;
        let y0 = y + t;
        let x1 = x + w - 1 - t;
        let y1 = y + h - 1 - t;
        for px in x0..=x1 {
            set_px(img, px, y0, color);
            set_px(img, px, y1, color);
        }
        for py in y0..=y1 {
            set_px(img, x0, py, color);
            set_px(img, x1, py, color);
        }
    }
}

fn fill_rect(img: &mut RgbImage, x: i32, y: i32, w: i32, h: i32, color: Rgb<u8>) {
    for py in y..(y + h) {
        for px in x..(x + w) {
            set_px(img, px, py, color);
        }
    }
}

fn draw_label_pill(img: &mut RgbImage, x: i32, y: i32, label: &str, scale: i32, bg: Rgb<u8>) {
    let char_w = 6 * scale;
    let pad_x = 3 * scale;
    let pad_y = 2 * scale;
    let pill_w = (label.len() as i32) * char_w + pad_x * 2 - scale;
    let pill_h = 7 * scale + pad_y * 2;

    let clamped_x = x.clamp(0, (img.width() as i32 - pill_w).max(0));
    let clamped_y = if y >= pill_h {
        y - pill_h
    } else {
        y.clamp(0, (img.height() as i32 - pill_h).max(0))
    };

    fill_rect(img, clamped_x, clamped_y, pill_w, pill_h, bg);
    let fg = Rgb([255, 255, 255]);
    for (ci, ch) in label.chars().enumerate() {
        let bits = glyph_5x7(ch);
        let gx = clamped_x + pad_x + (ci as i32) * char_w;
        let gy = clamped_y + pad_y;
        for (row, &mask) in bits.iter().enumerate() {
            for col in 0..5 {
                if (mask & (1 << (4 - col))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            set_px(img, gx + col * scale + sx, gy + (row as i32) * scale + sy, fg);
                        }
                    }
                }
            }
        }
    }
}

/// Fast 24-bit RGB PNG encoding (`Compression::Fast` + `FilterType::NoFilter`, 25% less data than RGBA).
pub fn encode_fast_png(rgb: &RgbImage) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity((rgb.width() * rgb.height()) as usize / 3);
    {
        let mut encoder = png::Encoder::new(&mut out, rgb.width(), rgb.height());
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::FilterType::NoFilter);
        let mut writer = encoder.write_header().context("write png header")?;
        writer.write_image_data(rgb.as_raw()).context("write png data")?;
    }
    Ok(out)
}

/// Convert JPEG bytes to fast-compressed RGB PNG bytes (or pass-through if already PNG).
pub fn transcode_to_fast_png(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(bytes.to_vec());
    }
    let dyn_img = image::load_from_memory(bytes).context("decode image for png transcode")?;
    encode_fast_png(&dyn_img.to_rgb8())
}

/// Convert PNG bytes to fast JPEG bytes (or pass-through if already JPEG).
pub fn transcode_to_jpeg(bytes: &[u8], quality: u8) -> Result<Vec<u8>> {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return Ok(bytes.to_vec());
    }
    let dyn_img = image::load_from_memory(bytes).context("decode image for jpeg transcode")?;
    let rgb = dyn_img.to_rgb8();
    let mut out = Cursor::new(Vec::with_capacity(bytes.len() / 3));
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder.encode_image(&rgb).context("encode jpeg")?;
    Ok(out.into_inner())
}

/// Draws Set-of-Marks `@eN` bounding boxes and labels onto a PNG or JPEG screenshot,
/// outputting a fast 24-bit RGB PNG.
pub fn annotate_screenshot_png(raw_image: &[u8], a11y: &A11ySnapshot) -> Result<Vec<u8>> {
    let mut img = image::load_from_memory(raw_image)
        .context("decode screenshot for annotation")?
        .to_rgb8();

    let scale_x = if a11y.viewport_w > 0.0 {
        (img.width() as f64) / a11y.viewport_w
    } else {
        a11y.dpr.max(1.0)
    };
    let scale_y = if a11y.viewport_h > 0.0 {
        (img.height() as f64) / a11y.viewport_h
    } else {
        a11y.dpr.max(1.0)
    };
    let pixel_scale = if scale_x >= 1.5 { 2 } else { 1 };
    let border = 2 * pixel_scale;

    for (idx, el) in a11y.elements.iter().enumerate() {
        let x = (el.rect.x * scale_x).round() as i32;
        let y = (el.rect.y * scale_y).round() as i32;
        let w = (el.rect.w * scale_x).round() as i32;
        let h = (el.rect.h * scale_y).round() as i32;
        if w <= 0 || h <= 0 || x >= img.width() as i32 || y >= img.height() as i32 || x + w <= 0 || y + h <= 0 {
            continue;
        }
        let color = PALETTE[idx % PALETTE.len()];
        draw_rect_outline(&mut img, x, y, w, h, border, color);
        let label = format!("@{}", el.r#ref);
        draw_label_pill(&mut img, x, y, &label, pixel_scale, color);
    }

    encode_fast_png(&img)
}

pub fn decode_png_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    let img = image::load_from_memory_with_format(bytes, ImgFmt::Png)?;
    Ok((img.width(), img.height()))
}
