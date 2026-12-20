//! Native Win32 clipboard reads: files (`CF_HDROP`), text (`CF_UNICODETEXT`) and bitmaps (`CF_DIB`/`CF_DIBV5`)
//! without starting a PowerShell process. PowerShell stays as the fallback in `clipboard.rs` for an unusual
//! clipboard or when another program holds the clipboard open past the retry window.
use super::Clipboard;
use image::{ImageFormat, RgbaImage};
use std::io::Cursor;
use std::ptr;
use std::time::Duration;
use windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;
const MAX_TEXT_UNITS: usize = 10_000_000;
const MAX_PIXELS: u64 = 64_000_000;

struct Open;

impl Drop for Open {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

/// Opens the clipboard, retrying briefly: another process may hold it for a few milliseconds while copying.
fn open() -> Option<Open> {
    for _ in 0..10 {
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            return Some(Open);
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    None
}

/// Copies one clipboard format's bytes while the clipboard is open.
unsafe fn clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    let handle = unsafe { GetClipboardData(format) };
    if handle.is_null() {
        return None;
    }
    let size = unsafe { GlobalSize(handle) };
    let data = unsafe { GlobalLock(handle) } as *const u8;
    if data.is_null() || size == 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, size) }.to_vec();
    unsafe { GlobalUnlock(handle) };
    Some(bytes)
}

/// The paths in a `DROPFILES` block: `pFiles` is the offset to NUL-terminated names (UTF-16 when `fWide`),
/// ending at an empty name. `fWide` sits at byte 16 (`pFiles`, `pt`, `fNC` precede it).
pub(super) fn dropped_paths(dropfiles: &[u8]) -> Vec<String> {
    let u32_at = |i: usize| {
        dropfiles
            .get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let (Some(offset), Some(wide)) = (u32_at(0), u32_at(16)) else {
        return Vec::new();
    };
    let Some(tail) = dropfiles.get(offset as usize..) else {
        return Vec::new();
    };
    let names: Vec<String> = if wide != 0 {
        let units: Vec<u16> = tail
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        units
            .split(|u| *u == 0)
            .map(String::from_utf16_lossy)
            .collect()
    } else {
        tail.split(|b| *b == 0)
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .collect()
    };
    names
        .into_iter()
        .take_while(|name| !name.is_empty())
        .collect()
}

fn text_while_open() -> Option<String> {
    let raw = unsafe { clipboard_bytes(CF_UNICODETEXT) }?;
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take(MAX_TEXT_UNITS)
        .take_while(|u| *u != 0)
        .collect();
    if units.is_empty() {
        return Some(String::new());
    }
    Some(String::from_utf16_lossy(&units))
}

fn normalize_text(text: String) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Files first, then text. `Err(())` means the clipboard could not be opened or read natively.
pub(super) fn read() -> Result<Clipboard, ()> {
    let _open = open().ok_or(())?;
    if let Some(bytes) = unsafe { clipboard_bytes(CF_HDROP) } {
        let files = dropped_paths(&bytes);
        if !files.is_empty() {
            return Ok(Clipboard::Files(files));
        }
    }
    match text_while_open() {
        Some(text) => {
            let text = normalize_text(text);
            if text.trim().is_empty() {
                Ok(Clipboard::None)
            } else {
                Ok(Clipboard::Text(text))
            }
        }
        None => Ok(Clipboard::None),
    }
}

/// Text (`CF_UNICODETEXT`), normalized to `\n`; `Ok(None)` when the clipboard has no text.
pub(super) fn text() -> Result<Option<String>, ()> {
    let _open = open().ok_or(())?;
    Ok(text_while_open().map(normalize_text))
}

/// A bitmap from `CF_DIB`/`CF_DIBV5` encoded as PNG. `Ok(None)` when the clipboard carries no bitmap; `Err(())`
/// when it carries one this decoder does not handle, so the PowerShell fallback can try.
pub(super) fn image() -> Result<Option<Vec<u8>>, ()> {
    let _open = open().ok_or(())?;
    let dib = unsafe { clipboard_bytes(CF_DIB) }.or_else(|| unsafe { clipboard_bytes(CF_DIBV5) });
    let Some(dib) = dib else {
        return Ok(None);
    };
    match dib_to_png(&dib) {
        Some(png) => Ok(Some(png)),
        None => Err(()),
    }
}

fn extract_channel(pixel: u32, mask: u32, default_shift: u32) -> u8 {
    if mask == 0 {
        return ((pixel >> default_shift) & 0xff) as u8;
    }
    let shift = mask.trailing_zeros();
    let max_val = (mask >> shift).max(1);
    let raw = (pixel & mask) >> shift;
    ((raw * 255 + max_val / 2) / max_val).min(255) as u8
}

/// Decodes an uncompressed `CF_DIB`/`CF_DIBV5` bitmap (24/32-bit, `BI_RGB` or `BI_BITFIELDS` masks) to PNG.
pub(super) fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < std::mem::size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let hdr = unsafe { ptr::read_unaligned(dib.as_ptr() as *const BITMAPINFOHEADER) };
    let width = hdr.biWidth;
    let height_abs = hdr.biHeight.unsigned_abs();
    let top_down = hdr.biHeight < 0;
    if width <= 0 || height_abs == 0 || (hdr.biBitCount != 32 && hdr.biBitCount != 24) {
        return None;
    }
    let w = width as u32;
    let h = height_abs;
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        return None;
    }
    let mut header_sz = hdr.biSize as usize;
    let mut masks = (
        0x00ff_0000u32,
        0x0000_ff00u32,
        0x0000_00ffu32,
        0xff00_0000u32,
    );
    let bitfields = hdr.biCompression == BI_BITFIELDS || hdr.biCompression == BI_ALPHABITFIELDS;
    if bitfields {
        // In a V4/V5 header the masks live inside the header (RedMask at offset 40); with a 40-byte header they
        // follow it and are part of the header area before the pixels.
        let mask_at = if hdr.biSize >= 52 {
            Some(40usize)
        } else if hdr.biSize == 40 {
            header_sz += 12;
            Some(40usize)
        } else {
            None
        };
        let mask_at = mask_at?;
        let mbytes = dib.get(mask_at..mask_at + 12)?;
        masks.0 = u32::from_le_bytes(mbytes[0..4].try_into().ok()?);
        masks.1 = u32::from_le_bytes(mbytes[4..8].try_into().ok()?);
        masks.2 = u32::from_le_bytes(mbytes[8..12].try_into().ok()?);
        masks.3 = if hdr.biSize >= 56 {
            dib.get(52..56)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(0)
        } else {
            0
        };
        if masks.3 == 0 {
            masks.3 = !(masks.0 | masks.1 | masks.2);
        }
    } else if hdr.biCompression != 0 {
        return None;
    }
    let px = dib.get(header_sz..)?;
    let bpp = (hdr.biBitCount / 8) as usize;
    let stride = ((w as usize * bpp) + 3) & !3;
    if px.len() < stride * (h as usize) {
        return None;
    }
    let mut img = RgbaImage::new(w, h);
    for row in 0..h {
        let src_row = if top_down { row } else { h - 1 - row };
        let line = &px[src_row as usize * stride..];
        for col in 0..w {
            let off = col as usize * bpp;
            let pixel = if bpp == 4 && bitfields {
                let word = u32::from_le_bytes(line[off..off + 4].try_into().ok()?);
                let r = extract_channel(word, masks.0, 16);
                let g = extract_channel(word, masks.1, 8);
                let b = extract_channel(word, masks.2, 0);
                let a = if masks.3 != 0 {
                    extract_channel(word, masks.3, 24)
                } else {
                    255
                };
                [r, g, b, if a == 0 { 255 } else { a }]
            } else {
                let b = line[off];
                let g = line[off + 1];
                let r = line[off + 2];
                let a = if bpp == 4 { line[off + 3] } else { 255 };
                [r, g, b, if bpp == 4 && a == 0 { 255 } else { a }]
            };
            img.put_pixel(col, row, image::Rgba(pixel));
        }
    }
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .ok()?;
    Some(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_dropped_path_is_read() {
        let mut drop = vec![0u8; 20];
        drop[0] = 20;
        drop[16] = 1;
        for part in [r"C:\a b\één.jpg", r"D:\two.png", "", "junk"] {
            for unit in part.encode_utf16().chain(std::iter::once(0)) {
                drop.extend_from_slice(&unit.to_le_bytes());
            }
        }
        assert_eq!(dropped_paths(&drop), [r"C:\a b\één.jpg", r"D:\two.png"]);
        assert!(dropped_paths(&drop[..10]).is_empty());
    }

    #[test]
    fn dib_bitfields_32bpp_decodes_cleanly() {
        let mut hdr: BITMAPINFOHEADER = unsafe { std::mem::zeroed() };
        hdr.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        hdr.biWidth = 2;
        hdr.biHeight = -1;
        hdr.biPlanes = 1;
        hdr.biBitCount = 32;
        hdr.biCompression = BI_BITFIELDS;
        let hdr_bytes = unsafe {
            std::slice::from_raw_parts(
                &hdr as *const _ as *const u8,
                std::mem::size_of::<BITMAPINFOHEADER>(),
            )
        };
        let mut dib = Vec::from(hdr_bytes);
        dib.extend_from_slice(&0x00ff_0000u32.to_le_bytes());
        dib.extend_from_slice(&0x0000_ff00u32.to_le_bytes());
        dib.extend_from_slice(&0x0000_00ffu32.to_le_bytes());
        dib.extend_from_slice(&0xffff_0000u32.to_le_bytes());
        dib.extend_from_slice(&0xff00_ff00u32.to_le_bytes());
        let png = dib_to_png(&dib).expect("BI_BITFIELDS DIB should decode to PNG");
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 255, 0, 255]);
    }
}
