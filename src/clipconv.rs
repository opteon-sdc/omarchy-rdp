//! Conversions between Wayland clipboard data and RDP clipboard formats.

use std::io::Cursor;

use anyhow::{Context as _, Result, bail, ensure};

/// Largest image accepted from either side (pixels).
const MAX_PIXELS: u64 = 8192 * 8192;

/// `CF_UNICODETEXT` (UTF-16LE, NUL-terminated, CRLF) from UTF-8 text.
pub fn text_to_rdp(text: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(text);
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    let mut prev = '\0';
    for ch in text.chars() {
        if ch == '\n' && prev != '\r' {
            out.extend_from_slice(&u16::from(b'\r').to_le_bytes());
        }
        let mut buf = [0u16; 2];
        for unit in ch.encode_utf16(&mut buf) {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        prev = ch;
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// UTF-8 text (LF line endings) from `CF_UNICODETEXT`.
pub fn text_from_rdp_unicode(data: &[u8]) -> Vec<u8> {
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units).replace("\r\n", "\n").into_bytes()
}

/// UTF-8 text (LF line endings) from `CF_TEXT` (treated as Latin-1 unless it is valid UTF-8).
pub fn text_from_rdp_ansi(data: &[u8]) -> Vec<u8> {
    let data = &data[..data.iter().position(|&b| b == 0).unwrap_or(data.len())];
    let text = match std::str::from_utf8(data) {
        Ok(s) => s.to_owned(),
        Err(_) => data.iter().map(|&b| char::from(b)).collect(),
    };
    text.replace("\r\n", "\n").into_bytes()
}

fn u16_at(d: &[u8], o: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(d.get(o..o + 2).context("truncated bitmap")?.try_into()?))
}

fn u32_at(d: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(d.get(o..o + 4).context("truncated bitmap")?.try_into()?))
}

/// PNG from a `CF_DIB` / `CF_DIBV5` (24 or 32 bits per pixel, uncompressed).
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    let header = u32_at(dib, 0)? as usize;
    ensure!(header >= 40, "unsupported bitmap header ({header} bytes)");
    let width = i32::from_le_bytes(u32_at(dib, 4)?.to_le_bytes());
    let height = i32::from_le_bytes(u32_at(dib, 8)?.to_le_bytes());
    let bpp = u16_at(dib, 14)?;
    let compression = u32_at(dib, 16)?;
    ensure!(width > 0 && height != 0, "empty bitmap");
    let (w, h) = (width as usize, height.unsigned_abs() as usize);
    ensure!((w as u64) * (h as u64) <= MAX_PIXELS, "bitmap too large");
    ensure!(bpp == 24 || bpp == 32, "unsupported bitmap depth {bpp}");

    // BI_RGB (0), BI_BITFIELDS (3) and BI_ALPHABITFIELDS (6); the masks are
    // assumed to be the usual BGR(A) layout.
    let mut offset = header;
    match compression {
        0 => {}
        3 if header == 40 => offset += 12,
        6 if header == 40 => offset += 16,
        3 | 6 => {}
        c => bail!("unsupported bitmap compression {c}"),
    }
    let stride = (w * usize::from(bpp)).div_ceil(32) * 4;
    let pixels = dib.get(offset..offset + stride * h).context("truncated bitmap pixels")?;

    let px = usize::from(bpp / 8);
    let mut rgba = Vec::with_capacity(w * h * 4);
    let mut any_alpha = false;
    for y in 0..h {
        // Positive height: rows are stored bottom-up.
        let row = if height > 0 { h - 1 - y } else { y };
        for p in pixels[row * stride..row * stride + w * px].chunks_exact(px) {
            let a = if px == 4 { p[3] } else { 255 };
            any_alpha |= a != 0;
            rgba.extend_from_slice(&[p[2], p[1], p[0], a]);
        }
    }
    if !any_alpha {
        // 32-bit BI_RGB usually leaves the 4th byte at zero: treat as opaque.
        for p in rgba.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
    }
    encode_png(&rgba, w as u32, h as u32)
}

pub fn encode_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.write_header()?.write_image_data(rgba)?;
    Ok(out)
}

/// `CF_DIB` (32-bit, bottom-up, BI_RGB) from a PNG.
pub fn png_to_dib(data: &[u8]) -> Result<Vec<u8>> {
    let mut dec = png::Decoder::new(Cursor::new(data));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info()?;
    let (w, h) = reader.info().size();
    ensure!(u64::from(w) * u64::from(h) <= MAX_PIXELS, "image too large");
    let mut buf = vec![0; reader.output_buffer_size().context("image too large")?];
    let info = reader.next_frame(&mut buf)?;
    let (w, h) = (info.width as usize, info.height as usize);
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => bail!("unexpected indexed image after expansion"),
    };

    let mut dib = Vec::with_capacity(40 + w * h * 4);
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(w as i32).to_le_bytes());
    dib.extend_from_slice(&(h as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    dib.extend_from_slice(&[0; 16]); // resolution, palette
    let row_len = info.line_size;
    for y in (0..h).rev() {
        for p in buf[y * row_len..y * row_len + w * channels].chunks_exact(channels) {
            let (r, g, b, a) = match *p {
                [v] => (v, v, v, 255),
                [v, a] => (v, v, v, a),
                [r, g, b] => (r, g, b, 255),
                [r, g, b, a] => (r, g, b, a),
                _ => unreachable!(),
            };
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Ok(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_round_trips_with_crlf_on_the_wire() {
        let text = "héllo\nwörld 🎉\r\nend";
        let wire = text_to_rdp(text.as_bytes());
        assert_eq!(&wire[wire.len() - 2..], &[0, 0]);
        assert_eq!(String::from_utf8(text_from_rdp_unicode(&wire)).unwrap(), "héllo\nwörld 🎉\nend");
        assert_eq!(text_from_rdp_ansi(b"caf\xe9\r\n\0junk"), "café\n".as_bytes());
    }

    #[test]
    fn images_round_trip_through_dib() {
        let (w, h) = (3u32, 2u32);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 40, 255 - i as u8, 7, 255]).collect();
        let png = encode_png(&rgba, w, h).unwrap();
        let dib = png_to_dib(&png).unwrap();
        let back = dib_to_png(&dib).unwrap();
        let mut dec = png::Decoder::new(Cursor::new(back)).read_info().unwrap();
        let mut buf = vec![0; dec.output_buffer_size().unwrap()];
        dec.next_frame(&mut buf).unwrap();
        assert_eq!(buf, rgba);
    }
}
