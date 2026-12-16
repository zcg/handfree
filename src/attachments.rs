//! Budgets for the images a person attaches, kept apart from file previews and the model's own tool output.

use std::io::{Cursor, Read};
use std::path::Path;

use image::{DynamicImage, ImageDecoder, ImageFormat, imageops::FilterType};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::export;

/// The most an attachment may be on disk or in a paste. The browser checks the same number, so a picture that
/// the page accepted is never refused here for its size alone.
pub const INPUT_MAX: usize = 20_000_000;
/// The most images one message may carry.
pub const IMAGES_MAX: usize = 8;
/// Eight base64 attachments must still fit in the 64 MB message envelope, with room for text.
pub const OUTPUT_MAX: usize = 4_000_000;
/// Below this no copy could carry a picture worth looking at, whatever the budget.
pub const OUTPUT_MIN: usize = 1024;
/// A picture with more pixels than this is not a photo a person dropped in, and decoding it would cost memory.
const PIXELS_MAX: u64 = 40_000_000;
/// The longest side kept, whatever the budget: a phone photo is worth no more detail than this to a model.
const SIDE_MAX: u32 = 4096;
/// JPEG quality for the re-encoded copy; the loop below lowers the size, not the quality, until it fits.
const JPEG_QUALITY: u8 = 90;
/// How many times a copy may be shrunk before it is called too large.
const SHRINK_STEPS: usize = 8;
/// What the person reads when the bytes are not a picture any decoder here knows.
const UNREADABLE: &str = "could not read this image";
/// What the person reads when the picture could be read but not written back out.
const UNWRITABLE: &str = "could not prepare this image";

/// A session may need a smaller copy for its model or gateway; never more than the envelope allows.
pub fn budget(cfg: &Config) -> usize {
    clamp(cfg.number("image_max_bytes"))
}

/// The same budget for settings that are still a plain map: what the server words before a session exists.
pub fn budget_of(settings: &Map<String, Value>) -> usize {
    clamp(
        settings
            .get("image_max_bytes")
            .and_then(Value::as_i64)
            .map(|n| n as f64),
    )
}

fn clamp(limit: Option<f64>) -> usize {
    match limit {
        Some(n) if n > 0.0 => (n as usize).min(OUTPUT_MAX),
        _ => OUTPUT_MAX,
    }
}

/// A file as it was dropped or named, read up to one byte past the limit so "too large" can be told apart from
/// "exactly large enough" without reading the whole thing.
pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(INPUT_MAX as u64 + 1)
        .read_to_end(&mut data)?;
    Ok(data)
}

/// The bytes to send: the picture itself when it fits, else a smaller copy in the same format family.
///
/// This is the terminal's equivalent of the browser's canvas path, so a paste or a named file ends up the same
/// size whichever interface the person used.
pub fn prepare(data: Vec<u8>, limit: usize) -> Result<Vec<u8>, String> {
    if data.len() > INPUT_MAX {
        return Err("too large · limit 20 MB".into());
    }
    let mime = export::image_mime(&data);
    if mime.is_empty() {
        return Err("not a valid image".into());
    }
    if data.len() <= limit {
        return Ok(data);
    }
    if limit < OUTPUT_MIN {
        return Err("too large".into());
    }
    // Only an oversized paste or file is decoded: a picture that already fits is never re-encoded, so its
    // pixels reach the model exactly as they were saved.
    let jpeg = mime == "image/jpeg";
    // A decoder can panic on a crafted file; the page and Pillow answer with a message instead of taking the
    // interface down with them.
    let mut picture =
        std::panic::catch_unwind(|| decode(&data)).unwrap_or_else(|_| Err(UNREADABLE.into()))?;
    picture = if jpeg {
        DynamicImage::ImageRgb8(picture.to_rgb8())
    } else {
        DynamicImage::ImageRgba8(picture.to_rgba8())
    };
    if picture.width() > SIDE_MAX || picture.height() > SIDE_MAX {
        picture = picture.thumbnail(SIDE_MAX, SIDE_MAX);
    }
    for _ in 0..SHRINK_STEPS {
        let out = std::panic::catch_unwind(|| encode(&picture, jpeg))
            .unwrap_or_else(|_| Err(UNWRITABLE.into()))?;
        if out.len() <= limit {
            return Ok(out);
        }
        // Preserve small text: scale by the estimated excess area, not by a fixed half each time.
        let scale = ((limit as f64 / out.len() as f64).sqrt() * 0.96).min(0.9);
        let width = ((picture.width() as f64 * scale).round() as u32).max(1);
        let height = ((picture.height() as f64 * scale).round() as u32).max(1);
        picture = picture.resize(width, height, FilterType::Lanczos3);
    }
    Err("too large after resizing".into())
}

/// The picture the bytes hold, upright, with its pixel count checked before the decode allocates for it.
fn decode(data: &[u8]) -> Result<DynamicImage, String> {
    let reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|_| UNREADABLE.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|_| UNREADABLE.to_string())?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > PIXELS_MAX {
        return Err("too many pixels · limit 40 MP".into());
    }
    // A phone's own rotation lives in the EXIF block, not in the pixels: without this the model sees it sideways.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut picture = DynamicImage::from_decoder(decoder).map_err(|_| UNREADABLE.to_string())?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

/// The picture as the bytes of its format family: a JPEG stays a JPEG, everything else becomes a PNG.
fn encode(picture: &DynamicImage, jpeg: bool) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    if jpeg {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
            .encode_image(picture)
            .map_err(|_| UNWRITABLE.to_string())?;
    } else {
        picture
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .map_err(|_| UNWRITABLE.to_string())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A deterministic noisy picture: noise does not compress away, so its size is a fair test of a budget.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut picture = image::RgbaImage::new(width, height);
        let mut seed: u32 = 0x1234_5678;
        for (_, _, pixel) in picture.enumerate_pixels_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *pixel = image::Rgba([(seed >> 24) as u8, (seed >> 16) as u8, seed as u8, 255]);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(picture)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn a_budget_never_exceeds_the_envelope() {
        let mut cfg = Config::defaults();
        assert_eq!(budget(&cfg), OUTPUT_MAX, "the default is the envelope");
        cfg.0.insert("image_max_bytes".into(), json!(2_000_000));
        assert_eq!(budget(&cfg), 2_000_000, "a session may ask for less");
        cfg.0.insert("image_max_bytes".into(), json!(9_000_000));
        assert_eq!(
            budget(&cfg),
            OUTPUT_MAX,
            "never more than eight copies can carry"
        );
        cfg.0.insert("image_max_bytes".into(), json!(0));
        assert_eq!(
            budget(&cfg),
            OUTPUT_MAX,
            "zero is no limit, not an empty one"
        );
    }

    #[test]
    fn a_budget_read_from_plain_settings_matches_the_session_one() {
        let mut settings = Map::new();
        settings.insert("image_max_bytes".into(), json!(1_500_000));
        assert_eq!(budget_of(&settings), 1_500_000);
        assert_eq!(budget_of(&Map::new()), OUTPUT_MAX);
    }

    #[test]
    fn a_picture_that_fits_is_never_re_encoded() {
        let data = png(8, 8);
        let out = prepare(data.clone(), OUTPUT_MAX).unwrap();
        assert_eq!(out, data, "the bytes reach the model exactly as saved");
    }

    #[test]
    fn a_picture_over_the_budget_is_shrunk_to_fit_and_keeps_its_shape() {
        let data = png(1200, 1200);
        assert!(
            data.len() > 400_000,
            "the fixture is bigger than the budget: {}",
            data.len()
        );
        let out = prepare(data, 200_000).unwrap();
        assert!(out.len() <= 200_000, "the copy fits: {}", out.len());
        let picture = image::load_from_memory(&out).expect("still a picture");
        assert!(picture.width() < 1200, "and it was made smaller");
        assert_eq!(picture.width(), picture.height(), "its shape is kept");
    }

    #[test]
    fn what_is_not_a_picture_is_refused_with_what_to_tell_the_person() {
        assert_eq!(
            prepare(b"not an image".to_vec(), OUTPUT_MAX),
            Err("not a valid image".to_string())
        );
        let over = vec![0u8; INPUT_MAX + 1];
        assert_eq!(
            prepare(over, OUTPUT_MAX),
            Err("too large · limit 20 MB".to_string())
        );
        let small = png(64, 64);
        assert!(small.len() > OUTPUT_MIN);
        assert_eq!(
            prepare(small, OUTPUT_MIN - 1),
            Err("too large".to_string()),
            "no copy could be worth sending"
        );
    }
}
