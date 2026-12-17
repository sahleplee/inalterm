//! Pasting what is not text: an image on the clipboard becomes a PNG file in `%TEMP%\inalterm\paste` and its path is
//! pasted (agent CLIs attach an image when its path is pasted); files copied in Explorer (CF_HDROP) paste as their
//! paths. The image is encoded on a background thread with the image crate. Files older than a day are removed at
//! start.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// What the clipboard has besides text.
pub enum Other {
    /// PNG bytes as they were on the clipboard (browsers, the Snipping Tool): written out as they are.
    Png(Vec<u8>),
    /// A device-independent bitmap (CF_DIBV5 or CF_DIB): header, optional masks or palette, pixels.
    Dib(Vec<u8>),
    Files(Vec<PathBuf>),
}

pub fn paste_dir() -> PathBuf {
    std::env::temp_dir().join("inalterm").join("paste")
}

/// Removes paste files older than a day (on a background thread).
pub fn clean_old_pastes() {
    let _ = std::thread::Builder::new().name("inalterm-paste-clean".into()).spawn(|| {
        let Ok(dir) = std::fs::read_dir(paste_dir()) else { return };
        let day = Duration::from_secs(24 * 3600);
        for e in dir.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age > day);
            if old && e.file_name().to_string_lossy().starts_with("paste-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    });
}

/// Writes the image as `paste-<timestamp>.png` and returns its path.
pub fn save_png(other: Other) -> Result<PathBuf, String> {
    let png = match other {
        Other::Png(bytes) => bytes,
        Other::Dib(dib) => encode_png(&dib_to_rgba(&dib)?)?,
        Other::Files(_) => return Err("not an image".into()),
    };
    let dir = paste_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let path = dir.join(format!("paste-{stamp}.png"));
    std::fs::write(&path, png).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Paths as they are pasted: each quoted when it has a space or a character shells treat specially, spaces between.
#[cfg_attr(not(test), allow(dead_code))]
pub fn quote_paths(paths: &[impl AsRef<Path>]) -> String {
    quote_paths_for(paths, false)
}

/// Paths formatted for pasting into either a Windows shell or a WSL POSIX shell (`/mnt/<drive>/...` and
/// `\\wsl.localhost\<distro>\...` -> `/...`).
pub fn quote_paths_for(paths: &[impl AsRef<Path>], wsl: bool) -> String {
    paths
        .iter()
        .map(|p| {
            if wsl {
                let s = to_wsl_path(p.as_ref());
                if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "/:._-+@%,".contains(c)) {
                    s
                } else {
                    format!("'{}'", s.replace('\'', r"'\''"))
                }
            } else {
                let s = p.as_ref().to_string_lossy();
                if s.contains([' ', '&', '(', ')', '\'', ';', ',', '$', '`', '^', '%', '!']) {
                    format!("\"{s}\"")
                } else {
                    s.into_owned()
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Converts a Windows or `\\wsl.localhost\<distro>\...` path to its POSIX path inside WSL.
pub fn to_wsl_path(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    for prefix in ["//wsl.localhost/", "//wsl$/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return match rest.find('/') {
                Some(idx) => rest[idx..].to_string(),
                None => "/".to_string(),
            };
        }
    }
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        format!("/mnt/{}{}", (b[0] as char).to_ascii_lowercase(), &s[2..])
    } else {
        s
    }
}

fn encode_png(img: &image::RgbaImage) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::with_capacity(img.as_raw().len() / 4);
    // fast compression: a screenshot is pasted in a few tens of milliseconds, the file is a little bigger
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// One channel of a pixel by its bit mask, scaled to 0..=255.
fn channel(px: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones();
    let v = (px & mask) >> shift;
    if bits >= 8 { (v >> (bits - 8)) as u8 } else { ((v * 255) / ((1 << bits) - 1)) as u8 }
}

/// A CF_DIB / CF_DIBV5 bitmap (24 or 32 bits a pixel, BI_RGB or BI_BITFIELDS, bottom-up or top-down) as RGBA.
pub fn dib_to_rgba(dib: &[u8]) -> Result<image::RgbaImage, String> {
    let bad = || "not a bitmap this paste understands".to_string();
    let header = u32_at(dib, 0).ok_or_else(bad)? as usize;
    let width = u32_at(dib, 4).ok_or_else(bad)? as i32;
    let height = u32_at(dib, 8).ok_or_else(bad)? as i32;
    let bpp = u16_at(dib, 14).ok_or_else(bad)?;
    let compression = u32_at(dib, 16).ok_or_else(bad)?;
    let colors_used = u32_at(dib, 32).unwrap_or(0) as usize;
    if header < 40 || width <= 0 || height == 0 || width > 1 << 15 || height.unsigned_abs() > 1 << 15 {
        return Err(bad());
    }
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    if !(bpp == 24 || bpp == 32) || !(compression == BI_RGB || compression == BI_BITFIELDS && bpp == 32) {
        return Err(format!("{bpp}-bit bitmaps (compression {compression}) are not supported"));
    }
    let (w, h) = (width as usize, height.unsigned_abs() as usize);
    let top_down = height < 0;
    // where the masks are: inside a V4/V5 header, or right after a plain one
    let (mut rmask, mut gmask, mut bmask, mut amask) = (0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0u32);
    let mut pixels_at = header + colors_used * 4;
    if compression == BI_BITFIELDS {
        let at = if header >= 56 { 40 } else { header };
        rmask = u32_at(dib, at).ok_or_else(bad)?;
        gmask = u32_at(dib, at + 4).ok_or_else(bad)?;
        bmask = u32_at(dib, at + 8).ok_or_else(bad)?;
        if header >= 56 {
            amask = u32_at(dib, at + 12).unwrap_or(0);
        } else {
            pixels_at += 12;
        }
    } else if header >= 56 {
        amask = u32_at(dib, 52).unwrap_or(0);
    }
    let stride = (w * bpp as usize).div_ceil(32) * 4;
    let data = dib.get(pixels_at..pixels_at + stride * h).ok_or_else(bad)?;
    let mut out = vec![0u8; w * h * 4];
    let mut any_alpha = false;
    for y in 0..h {
        let src_row = if top_down { y } else { h - 1 - y };
        let row = &data[src_row * stride..src_row * stride + stride];
        let dst = &mut out[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let (r, g, b, a) = if bpp == 24 {
                (row[x * 3 + 2], row[x * 3 + 1], row[x * 3], 255)
            } else {
                let px = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap());
                // a plain 32-bit bitmap keeps alpha in the top byte, often left at zero
                let a = if amask != 0 { channel(px, amask) } else if compression == BI_RGB { (px >> 24) as u8 } else { 255 };
                (channel(px, rmask), channel(px, gmask), channel(px, bmask), a)
            };
            any_alpha |= a != 0;
            dst[x * 4..x * 4 + 4].copy_from_slice(&[r, g, b, a]);
        }
    }
    if bpp == 32 && !any_alpha {
        // an all-zero alpha channel means "no alpha", not "invisible"
        out.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p[3] = 255);
    }
    image::RgbaImage::from_raw(w as u32, h as u32, out).ok_or_else(bad)
}

/// What the clipboard has besides text: PNG, then CF_DIBV5, then CF_DIB, then CF_HDROP. `None` when it has none of
/// them or could not be opened.
#[cfg(windows)]
pub fn read_other() -> Option<Other> {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    const CF_DIB: u32 = 8;
    const CF_HDROP: u32 = 15;
    const CF_DIBV5: u32 = 17;

    unsafe fn bytes(h: HANDLE) -> Option<Vec<u8>> {
        let g = HGLOBAL(h.0);
        let size = unsafe { GlobalSize(g) };
        let p = unsafe { GlobalLock(g) } as *const u8;
        if p.is_null() || size == 0 {
            return None;
        }
        let v = unsafe { std::slice::from_raw_parts(p, size) }.to_vec();
        let _ = unsafe { GlobalUnlock(g) };
        Some(v)
    }

    unsafe {
        // another program may hold the clipboard for a moment
        let mut open = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                open = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !open {
            return None;
        }
        let png_format = RegisterClipboardFormatW(windows::core::w!("PNG"));
        let mut found = None;
        if png_format != 0 && IsClipboardFormatAvailable(png_format).is_ok()
            && let Ok(h) = GetClipboardData(png_format)
        {
            found = bytes(h).filter(|b| b.starts_with(b"\x89PNG")).map(Other::Png);
        }
        for fmt in [CF_DIBV5, CF_DIB] {
            if found.is_none() && IsClipboardFormatAvailable(fmt).is_ok()
                && let Ok(h) = GetClipboardData(fmt)
            {
                found = bytes(h).map(Other::Dib);
            }
        }
        if found.is_none() && IsClipboardFormatAvailable(CF_HDROP).is_ok()
            && let Ok(h) = GetClipboardData(CF_HDROP)
        {
            let drop = HDROP(h.0);
            let n = DragQueryFileW(drop, u32::MAX, None);
            let mut paths = Vec::new();
            for i in 0..n {
                let len = DragQueryFileW(drop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..got])));
            }
            if !paths.is_empty() {
                found = Some(Other::Files(paths));
            }
        }
        let _ = CloseClipboard();
        found
    }
}

#[cfg(not(windows))]
pub fn read_other() -> Option<Other> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2×2 DIB: red, green on the top row; blue, white below.
    fn dib(bpp: u16, top_down: bool, header: u32, bitfields: bool) -> Vec<u8> {
        let (w, h) = (2i32, 2i32);
        let mut d = Vec::new();
        d.extend(header.to_le_bytes());
        d.extend(w.to_le_bytes());
        d.extend((if top_down { -h } else { h }).to_le_bytes());
        d.extend(1u16.to_le_bytes());
        d.extend(bpp.to_le_bytes());
        d.extend((if bitfields { 3u32 } else { 0 }).to_le_bytes());
        d.resize(header as usize, 0);
        if bitfields {
            let masks = [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff, 0xff00_0000];
            if header >= 56 {
                for (i, m) in masks.iter().enumerate() {
                    d[40 + i * 4..44 + i * 4].copy_from_slice(&m.to_le_bytes());
                }
            } else {
                for m in &masks[..3] {
                    d.extend(m.to_le_bytes());
                }
            }
        }
        let top = [[255u8, 0, 0], [0, 255, 0]];
        let bottom = [[0u8, 0, 255], [255, 255, 255]];
        let rows = if top_down { [top, bottom] } else { [bottom, top] };
        for row in rows {
            let mut bytes = Vec::new();
            for [r, g, b] in row {
                bytes.extend([b, g, r]);
                if bpp == 32 {
                    bytes.push(0); // alpha left at zero, as most programs do
                }
            }
            while bytes.len() % 4 != 0 {
                bytes.push(0);
            }
            d.extend(bytes);
        }
        d
    }

    fn check(img: &image::RgbaImage) {
        assert_eq!(img.dimensions(), (2, 2));
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(img.get_pixel(0, 1).0, [0, 0, 255, 255]);
        assert_eq!(img.get_pixel(1, 1).0, [255, 255, 255, 255]);
    }

    #[test]
    fn dibs_become_rgba_whatever_their_layout() {
        for bpp in [24, 32] {
            for top_down in [false, true] {
                check(&dib_to_rgba(&dib(bpp, top_down, 40, false)).unwrap());
            }
        }
        check(&dib_to_rgba(&dib(32, false, 40, true)).unwrap());
        // V5 header with an alpha mask; alpha zero everywhere still means opaque
        check(&dib_to_rgba(&dib(32, true, 124, true)).unwrap());
        assert!(dib_to_rgba(&dib(16, false, 40, false)).is_err());
        assert!(dib_to_rgba(b"junk").is_err());
    }

    #[test]
    fn a_dib_is_saved_as_a_png_that_reads_back() {
        let path = save_png(Other::Dib(dib(24, false, 40, false))).unwrap();
        assert!(path.starts_with(paste_dir()));
        let back = image::open(&path).unwrap().to_rgba8();
        check(&back);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn paths_are_quoted_when_needed() {
        assert_eq!(quote_paths(&[r"C:\a\b.png", r"C:\My Files\c.txt"]), r#"C:\a\b.png "C:\My Files\c.txt""#);
    }
}
