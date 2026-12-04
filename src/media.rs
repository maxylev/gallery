//! Pictures: validate bytes, normalize them, store originals and thumbnails.
//!
//! Remote bytes are untrusted. [`inspect`] identifies the format from magic
//! bytes (never from a URL, file name or `Content-Type`), decodes the whole
//! picture within fixed size budgets, and accepts only JPEG, PNG/APNG, GIF,
//! WebP and BMP. [`process`] then turns BMP into PNG and, if asked, re-encodes
//! still pictures so metadata and trailing data (polyglots) are dropped.

mod files;

use std::io::Cursor;

use anyhow::{Context, Result, bail, ensure};
use image::{
    AnimationDecoder, DynamicImage, Frames, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb,
    RgbImage,
    codecs::{gif::GifDecoder, jpeg::JpegEncoder, png::PngDecoder, webp::WebPDecoder},
    imageops,
};
use serde::{Deserialize, Serialize};

pub use self::files::{
    MediaStore, THUMB_WIDTHS, content_type, original_path, parse_original, parse_thumb, thumb_path,
};
use crate::util::sha256_hex;

const MAX_FILE_BYTES: usize = 128 * 1024 * 1024;
const MAX_SIDE: u32 = 32_768;
const MAX_ALLOC: u64 = 1024 * 1024 * 1024;
/// The longest side of the copy uploaded for a reverse image search. Yandex
/// compares pictures at a much smaller size, so more pixels only slow uploads.
const SEARCH_SIDE: u32 = 1600;
/// Pictures within [`SEARCH_SIDE`] are still re-encoded above this size.
const SEARCH_BYTES: usize = 4 * 1024 * 1024;
const SEARCH_QUALITY: u8 = 90;
/// Quality of the copies sent to vision models.
const MODEL_QUALITY: u8 = 85;
const REENCODE_QUALITY: u8 = 92;
const THUMB_QUALITY: u8 = 82;
const MAX_FRAMES: u64 = 256;
const MAX_ANIMATION_PIXELS: u64 = 64 * 1024 * 1024;

/// Local file rules, applied to the decoded raster rather than URL or response headers.
///
/// Empty allowlists accept all supported values. `allowed_types` refers to
/// still/animated raster structure, not semantic categories such as “photo”.
#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct FileRules {
    pub min_width: Option<u32>,
    pub max_width: Option<u32>,
    pub min_height: Option<u32>,
    pub max_height: Option<u32>,
    /// Case-insensitive format names (`png`, `jpeg`/`jpg`, `gif`, `webp`, `bmp`)
    /// or the corresponding image MIME types.
    #[serde(alias = "formats")]
    pub allowed_formats: Vec<String>,
    /// Case-insensitive `still` or `animated`.
    #[serde(alias = "types")]
    pub allowed_types: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageType {
    Still,
    Animated,
}

impl ImageType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Still => "still",
            Self::Animated => "animated",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Inspection {
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub image_type: ImageType,
    /// Why the picture does not satisfy the configured [`FileRules`].
    pub reasons: Vec<String>,
}

/// The file extension of a supported MIME type.
pub fn extension(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/bmp" => Some("bmp"),
        _ => None,
    }
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    limits
}

fn checked_dimensions(decoder: &impl ImageDecoder, max_pixels: u64) -> Result<(u32, u32)> {
    let (width, height) = decoder.dimensions();
    ensure!(
        (1..=MAX_SIDE).contains(&width)
            && (1..=MAX_SIDE).contains(&height)
            && u64::from(width) * u64::from(height) <= max_pixels,
        "the image is {width}×{height}; at most {MAX_SIDE} pixels per side and {} megapixels are supported",
        max_pixels / 1_000_000
    );
    Ok((width, height))
}

fn decode_still(decoder: impl ImageDecoder) -> Result<()> {
    let size = decoder.total_bytes();
    ensure!(size <= MAX_ALLOC, "decoded image exceeds allocation limit");
    decoder.read_image(&mut vec![0; usize::try_from(size)?])?;
    Ok(())
}

fn count_frames(frames: Frames<'_>, (width, height): (u32, u32)) -> Result<u64> {
    let per_frame = u64::from(width) * u64::from(height);
    let budget = MAX_FRAMES.min(MAX_ANIMATION_PIXELS / per_frame);
    let mut count = 0;
    for frame in frames {
        ensure!(count < budget, "animation exceeds frame or canvas budget");
        frame?;
        count += 1;
    }
    ensure!(count > 0, "image has no decodable frames");
    Ok(count)
}

// The PNG image decoder can stop after the decoded pixels, before reading IEND.
// Check container framing and use acTL to verify we decoded every declared frame.
fn png_frames(mut chunks: &[u8]) -> Result<Option<u64>> {
    let mut declared_frames = None;
    let mut frame_controls = 0;
    loop {
        ensure!(chunks.len() >= 12, "PNG missing complete IEND chunk");
        let len = u32::from_be_bytes(chunks[..4].try_into()?) as usize;
        ensure!(len <= chunks.len() - 12, "truncated PNG chunk");
        match &chunks[4..8] {
            b"acTL" => {
                ensure!(len == 8 && declared_frames.is_none(), "invalid PNG acTL");
                let count = u64::from(u32::from_be_bytes(chunks[8..12].try_into()?));
                ensure!((1..=MAX_FRAMES).contains(&count), "invalid PNG frame count");
                declared_frames = Some(count);
            }
            b"fcTL" => {
                frame_controls += 1;
                ensure!(
                    len == 26 && declared_frames.is_some_and(|count| frame_controls <= count),
                    "invalid PNG frame control"
                );
            }
            b"IEND" => {
                ensure!(
                    chunks == b"\0\0\0\0IEND\xae\x42\x60\x82",
                    "invalid PNG IEND or trailing bytes"
                );
                ensure!(
                    frame_controls == declared_frames.unwrap_or(0),
                    "PNG animation frame count mismatch"
                );
                return Ok(declared_frames);
            }
            _ => {}
        }
        chunks = &chunks[12 + len..];
    }
}

/// Verify a raster within fixed input, canvas and animation budgets.
/// Unsupported, malformed or over-budget inputs fail; ordinary rule mismatches
/// are returned as reasons so a caller can decide whether to retain the picture.
/// APNG and animated WebP use their container animation signals; a GIF is
/// animated when it contains more than one frame. `max_pixels` bounds the
/// decoded canvas.
pub fn inspect(bytes: &[u8], rules: &FileRules, max_pixels: u64) -> Result<Inspection> {
    ensure!(
        bytes.len() <= MAX_FILE_BYTES,
        "image file exceeds byte limit"
    );
    let format = image::guess_format(bytes).context("unrecognized image format")?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        ImageFormat::Bmp => "image/bmp",
        _ => bail!("unsupported image format {format:?}"),
    };
    let data = Cursor::new(bytes);
    let ((width, height), image_type) = match format {
        ImageFormat::Png => {
            let expected = png_frames(&bytes[8..])?;
            let decoder = PngDecoder::with_limits(data, limits())?;
            let dims = checked_dimensions(&decoder, max_pixels)?;
            let image_type = if let Some(expected) = expected {
                ensure!(decoder.is_apng()?, "invalid PNG animation control");
                ensure!(
                    expected * u64::from(dims.0) * u64::from(dims.1) <= MAX_ANIMATION_PIXELS,
                    "animation exceeds canvas budget"
                );
                ensure!(
                    count_frames(decoder.apng()?.into_frames(), dims)? == expected,
                    "PNG animation frame count mismatch"
                );
                ImageType::Animated
            } else {
                decode_still(decoder)?;
                ImageType::Still
            };
            (dims, image_type)
        }
        ImageFormat::Gif => {
            ensure!(bytes.ends_with(b";"), "GIF missing trailer");
            let mut decoder = GifDecoder::new(data)?;
            decoder.set_limits(limits())?;
            let dims = checked_dimensions(&decoder, max_pixels)?;
            let count = count_frames(decoder.into_frames(), dims)?;
            (
                dims,
                if count > 1 {
                    ImageType::Animated
                } else {
                    ImageType::Still
                },
            )
        }
        ImageFormat::WebP => {
            let length = bytes.get(4..8).context("truncated WebP header")?;
            let length = u64::from(u32::from_le_bytes(length.try_into()?));
            ensure!(length + 8 == bytes.len() as u64, "invalid WebP RIFF length");
            let mut decoder = WebPDecoder::new(data)?;
            decoder.set_limits(limits())?;
            let dims = checked_dimensions(&decoder, max_pixels)?;
            let image_type = if decoder.has_animation() {
                count_frames(decoder.into_frames(), dims)?;
                ImageType::Animated
            } else {
                decode_still(decoder)?;
                ImageType::Still
            };
            (dims, image_type)
        }
        ImageFormat::Jpeg | ImageFormat::Bmp => {
            if format == ImageFormat::Jpeg {
                ensure!(
                    bytes.ends_with(b"\xff\xd9"),
                    "JPEG missing end-of-image marker"
                );
            }
            let mut reader = ImageReader::with_format(data, format);
            reader.limits(limits());
            let decoder = reader.into_decoder()?;
            let dims = checked_dimensions(&decoder, max_pixels)?;
            decode_still(decoder)?;
            (dims, ImageType::Still)
        }
        _ => unreachable!("unsupported formats were rejected above"),
    };

    let mut reasons = Vec::new();
    for (name, actual, min, max) in [
        ("width", width, rules.min_width, rules.max_width),
        ("height", height, rules.min_height, rules.max_height),
    ] {
        if let Some(min) = min.filter(|min| actual < *min) {
            reasons.push(format!("{name} {actual} is below minimum {min}"));
        }
        if let Some(max) = max.filter(|max| actual > *max) {
            reasons.push(format!("{name} {actual} exceeds maximum {max}"));
        }
    }
    if !rules.allowed_formats.is_empty()
        && !rules.allowed_formats.iter().any(|allowed| {
            let allowed = allowed.trim();
            allowed.eq_ignore_ascii_case(mime)
                || allowed.eq_ignore_ascii_case(extension(mime).unwrap())
                || (format == ImageFormat::Jpeg && allowed.eq_ignore_ascii_case("jpeg"))
        })
    {
        reasons.push(format!("format {mime} is not allowed"));
    }
    if !rules.allowed_types.is_empty()
        && !rules
            .allowed_types
            .iter()
            .any(|allowed| allowed.trim().eq_ignore_ascii_case(image_type.as_str()))
    {
        reasons.push(format!("image type {} is not allowed", image_type.as_str()));
    }
    Ok(Inspection {
        mime,
        width,
        height,
        image_type,
        reasons,
    })
}

/// Decode the first frame with its EXIF orientation applied.
fn decode_first(bytes: &[u8], max_pixels: u64) -> Result<DynamicImage> {
    let format = image::guess_format(bytes).context("unrecognized image format")?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits());
    let mut decoder = reader.into_decoder()?;
    checked_dimensions(&decoder, max_pixels)?;
    let orientation = decoder.orientation()?;
    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

/// Flatten transparency onto white, which JPEG cannot represent.
fn flatten(picture: &DynamicImage) -> RgbImage {
    if picture.color().has_alpha() {
        let rgba = picture.to_rgba8();
        RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            let over =
                |c: u8| ((u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a))) / 255) as u8;
            Rgb([over(r), over(g), over(b)])
        })
    } else {
        picture.to_rgb8()
    }
}

fn encode_jpeg(picture: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality).encode_image(picture)?;
    Ok(out)
}

/// A copy of a picture suited to Yandex's reverse image search, or `None` when
/// the original can be uploaded as it is. Large, heavy, or BMP pictures become
/// a JPEG whose longest side is at most [`SEARCH_SIDE`], with the EXIF
/// orientation applied and transparency flattened onto white. Animations
/// keep only their first frame. The stored original is never changed.
pub(crate) fn search_copy(bytes: &[u8], max_pixels: u64) -> Result<Option<Vec<u8>>> {
    let format = image::guess_format(bytes).context("unrecognized image format")?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits());
    let decoder = reader.into_decoder()?;
    let (width, height) = checked_dimensions(&decoder, max_pixels)?;
    drop(decoder);
    if width.max(height) <= SEARCH_SIDE && bytes.len() <= SEARCH_BYTES && format != ImageFormat::Bmp
    {
        return Ok(None);
    }
    let mut picture = decode_first(bytes, max_pixels)?;
    if picture.width().max(picture.height()) > SEARCH_SIDE {
        picture = picture.thumbnail(SEARCH_SIDE, SEARCH_SIDE);
    }
    Ok(Some(encode_jpeg(&flatten(&picture), SEARCH_QUALITY)?))
}

/// A JPEG copy of a picture's first frame for a vision model: its longest side
/// is at most `max_side`, the EXIF orientation is applied and transparency is
/// flattened onto white. The stored original is never changed.
pub(crate) fn model_copy(bytes: &[u8], max_pixels: u64, max_side: u32) -> Result<Vec<u8>> {
    let mut picture = decode_first(bytes, max_pixels)?;
    if picture.width().max(picture.height()) > max_side {
        picture = picture.thumbnail(max_side, max_side);
    }
    encode_jpeg(&flatten(&picture), MODEL_QUALITY)
}

/// How [`process`] treats a picture.
#[derive(Debug, Clone, Copy)]
pub struct ProcessOptions {
    /// The largest accepted canvas, in pixels.
    pub max_pixels: u64,
    /// Re-encode still JPEG and PNG to drop metadata and trailing data. This is
    /// lossy for JPEG and discards color profiles.
    pub reencode: bool,
}

/// A verified picture ready to store, content-addressed by its final bytes.
#[derive(Debug)]
pub struct Processed {
    pub bytes: Vec<u8>,
    /// The SHA-256 of `bytes`, the picture's identity.
    pub sha256: String,
    /// What the stored file is; `reasons` are about the picture as downloaded.
    pub info: Inspection,
}

impl Processed {
    /// The extension of the stored file.
    pub fn extension(&self) -> &'static str {
        extension(self.info.mime).expect("processed pictures have a supported MIME type")
    }
}

/// Verify `bytes` and prepare them for storage: BMP becomes PNG, and with
/// [`ProcessOptions::reencode`] still JPEG and PNG are re-encoded. Animations
/// are never re-encoded. Rule mismatches are reported in `info.reasons`.
pub fn process(bytes: &[u8], rules: &FileRules, options: ProcessOptions) -> Result<Processed> {
    let mut info = inspect(bytes, rules, options.max_pixels)?;
    let converted = match (info.mime, info.image_type) {
        ("image/bmp", _) => Some(encode_png(&decode_first(bytes, options.max_pixels)?)?),
        ("image/png", ImageType::Still) if options.reencode => {
            Some(encode_png(&decode_first(bytes, options.max_pixels)?)?)
        }
        ("image/jpeg", ImageType::Still) if options.reencode => {
            let picture = decode_first(bytes, options.max_pixels)?;
            Some(encode_jpeg(&picture.to_rgb8(), REENCODE_QUALITY)?)
        }
        _ => None,
    };
    let Some(converted) = converted else {
        return Ok(Processed {
            sha256: sha256_hex(bytes),
            bytes: bytes.to_vec(),
            info,
        });
    };
    // The stored file must pass the same checks as any other.
    let stored = inspect(&converted, &FileRules::default(), options.max_pixels)
        .context("the re-encoded picture is invalid")?;
    info.mime = stored.mime;
    info.width = stored.width;
    info.height = stored.height;
    info.image_type = stored.image_type;
    Ok(Processed {
        sha256: sha256_hex(&converted),
        bytes: converted,
        info,
    })
}

fn encode_png(picture: &DynamicImage) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    picture.write_to(&mut out, ImageFormat::Png)?;
    Ok(out.into_inner())
}

/// JPEG thumbnails of a picture's first frame, one per [`THUMB_WIDTHS`] entry
/// in ascending order. Pictures narrower than a width keep their size.
pub fn thumbnails(bytes: &[u8], max_pixels: u64) -> Result<Vec<(u32, Vec<u8>)>> {
    let flat = flatten(&decode_first(bytes, max_pixels)?);
    THUMB_WIDTHS
        .iter()
        .map(|&width| {
            let scaled = if flat.width() > width {
                let height = (u64::from(flat.height()) * u64::from(width))
                    .div_ceil(u64::from(flat.width()))
                    .max(1) as u32;
                imageops::thumbnail(&flat, width, height)
            } else {
                flat.clone()
            };
            Ok((width, encode_jpeg(&scaled, THUMB_QUALITY)?))
        })
        .collect()
}

impl MediaStore {
    /// Store a processed picture's original and its thumbnails. Nothing is
    /// rewritten when everything is already on disk.
    pub fn save(&self, processed: &Processed, max_pixels: u64) -> Result<()> {
        let extension = processed.extension();
        if self.is_complete(&processed.sha256, extension)? {
            return Ok(());
        }
        let thumbs = thumbnails(&processed.bytes, max_pixels).context("generate thumbnails")?;
        self.store_original(&processed.sha256, extension, &processed.bytes)?;
        for (width, bytes) in thumbs {
            self.store_thumb(&processed.sha256, width, &bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use image::{Frame, RgbaImage, codecs::gif::GifEncoder};

    const PIXELS: u64 = 100_000_000;

    fn check(bytes: &[u8], rules: &FileRules) -> Result<Inspection> {
        inspect(bytes, rules, PIXELS)
    }

    pub(crate) fn raster_fixture(format: ImageFormat, width: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(width, 2)
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    fn gif(frames: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        GifEncoder::new(&mut bytes)
            .encode_frames((0..frames).map(|_| Frame::new(RgbaImage::new(1, 1))))
            .unwrap();
        bytes
    }

    fn animated_png() -> Vec<u8> {
        // Two 2×1 lossless frames, one red and one green.
        STANDARD
            .decode(concat!(
                "iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAYAAAD0In+KAAAACGFjVEwAAAACAAAAAPONk3AAAAAa",
                "ZmNUTAAAAAAAAAACAAAAAQAAAAAAAAAAAAEACgAA+Sm2eQAAAA5JREFUeJxj+M/A8B+EARH3A/3j",
                "xfXvAAAAGmZjVEwAAAABAAAAAgAAAAEAAAAAAAAAAAABAAoAAGJaXK0AAAAQZmRBVAAAAAJ4nGNg",
                "+A+BAA/5A/24D15ZAAAAAElFTkSuQmCC",
            ))
            .unwrap()
    }

    #[test]
    fn detects_raster_format_and_dimensions_from_bytes() {
        for (format, mime) in [
            (ImageFormat::Png, "image/png"),
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::Gif, "image/gif"),
            (ImageFormat::WebP, "image/webp"),
            (ImageFormat::Bmp, "image/bmp"),
        ] {
            let bytes = raster_fixture(format, 3);
            let info = check(&bytes, &FileRules::default()).unwrap();
            assert_eq!((info.mime, info.width, info.height), (mime, 3, 2));
            assert_eq!(info.image_type, ImageType::Still);
            assert!(info.reasons.is_empty());
        }
    }

    #[test]
    fn distinguishes_animation_and_returns_specific_rule_mismatches() {
        let bytes = gif(2);
        let rules = FileRules {
            min_width: Some(2),
            max_height: Some(0),
            allowed_formats: vec!["jpg".into()],
            allowed_types: vec!["still".into()],
            ..Default::default()
        };
        let info = check(&bytes, &rules).unwrap();
        assert_eq!(info.image_type, ImageType::Animated);
        assert_eq!(info.reasons.len(), 4);
        assert!(
            check(&gif(1), &FileRules::default()).is_ok_and(|i| i.image_type == ImageType::Still)
        );
        assert!(check(&gif(MAX_FRAMES + 1), &FileRules::default()).is_err());
    }

    #[test]
    fn recognizes_apng_and_animated_webp() {
        let webp = concat!(
            "UklGRoQAAABXRUJQVlA4WAoAAAACAAAAAQAAAAAAQU5JTQYAAAD/////AABBTk1GKAAAAAAAAAAA",
            "AAEAAAAAAGQAAAJWUDhMDwAAAC8BAAAABxD9j/4HIqL/AQBBTk1GKAAAAAAAAAAAAAEAAAAAAGQA",
            "AABWUDhMDwAAAC8BAAAAB9D/iP4HIqL/AQA=",
        );
        for (mime, bytes) in [
            ("image/png", animated_png()),
            ("image/webp", STANDARD.decode(webp).unwrap()),
        ] {
            let info = check(&bytes, &FileRules::default()).unwrap();
            assert_eq!((info.mime, info.width, info.height), (mime, 2, 1));
            assert_eq!(info.image_type, ImageType::Animated);
        }
    }

    #[test]
    fn rejects_spoofed_truncated_and_oversize_rasters() {
        let rules = FileRules::default();
        assert!(check(b"<svg xmlns='http://www.w3.org/2000/svg'/>", &rules).is_err());
        assert!(check(b"GIF89a;", &rules).is_err());
        let mut png = raster_fixture(ImageFormat::Png, 2);
        png.truncate(png.len() - 12);
        assert!(check(&png, &rules).is_err());
        assert!(check(&raster_fixture(ImageFormat::Bmp, MAX_SIDE + 1), &rules).is_err());
    }

    #[test]
    fn the_pixel_budget_is_configurable() {
        let wide = raster_fixture(ImageFormat::Png, 20_000);
        assert_eq!(check(&wide, &FileRules::default()).unwrap().width, 20_000);
        assert!(inspect(&wide, &FileRules::default(), 39_999).is_err());
        assert!(inspect(&wide, &FileRules::default(), 40_000).is_ok());
        let error = inspect(&wide, &FileRules::default(), 39_999).unwrap_err();
        assert!(format!("{error:#}").contains("megapixels"));
        assert!(search_copy(&wide, 1_000).is_err());
    }

    #[test]
    fn bmp_is_converted_to_png() {
        let bmp = raster_fixture(ImageFormat::Bmp, 5);
        let processed = process(
            &bmp,
            &FileRules::default(),
            ProcessOptions {
                max_pixels: PIXELS,
                reencode: false,
            },
        )
        .unwrap();
        assert_eq!(
            (
                processed.info.mime,
                processed.info.width,
                processed.info.height,
                processed.extension()
            ),
            ("image/png", 5, 2, "png")
        );
        assert_eq!(
            image::guess_format(&processed.bytes).unwrap(),
            ImageFormat::Png
        );
        assert_eq!(processed.sha256, sha256_hex(&processed.bytes));
        // Rules judge the picture as downloaded.
        let rules = FileRules {
            allowed_formats: vec!["png".into()],
            ..Default::default()
        };
        let rejected = process(
            &bmp,
            &rules,
            ProcessOptions {
                max_pixels: PIXELS,
                reencode: false,
            },
        )
        .unwrap();
        assert_eq!(rejected.info.reasons, ["format image/bmp is not allowed"]);
    }

    #[test]
    fn untouched_pictures_keep_their_exact_bytes() {
        let png = raster_fixture(ImageFormat::Png, 4);
        let options = ProcessOptions {
            max_pixels: PIXELS,
            reencode: false,
        };
        let processed = process(&png, &FileRules::default(), options).unwrap();
        assert_eq!(processed.bytes, png);
        assert_eq!(processed.sha256, sha256_hex(&png));
        // Animations survive even when re-encoding is on.
        let apng = animated_png();
        let options = ProcessOptions {
            max_pixels: PIXELS,
            reencode: true,
        };
        assert_eq!(
            process(&apng, &FileRules::default(), options)
                .unwrap()
                .bytes,
            apng
        );
        let gif = gif(2);
        assert_eq!(
            process(&gif, &FileRules::default(), options).unwrap().bytes,
            gif
        );
    }

    #[test]
    fn reencoding_drops_metadata_chunks() {
        let mut png = raster_fixture(ImageFormat::Png, 4);
        let text = b"\0\0\0\x20tEXtDescription\0original image bytes\x05\x82\xb7E";
        let end = png.len() - 12;
        png.splice(end..end, text.iter().copied());
        assert!(check(&png, &FileRules::default()).is_ok());
        let options = ProcessOptions {
            max_pixels: PIXELS,
            reencode: true,
        };
        let processed = process(&png, &FileRules::default(), options).unwrap();
        assert!(!processed.bytes.windows(4).any(|w| w == b"tEXt"));
        assert_eq!((processed.info.width, processed.info.height), (4, 2));
        assert_ne!(processed.sha256, sha256_hex(&png));

        let jpeg = raster_fixture(ImageFormat::Jpeg, 8);
        let processed = process(&jpeg, &FileRules::default(), options).unwrap();
        assert_eq!(processed.info.mime, "image/jpeg");
        assert_eq!((processed.info.width, processed.info.height), (8, 2));
    }

    #[test]
    fn thumbnails_are_scaled_jpegs_of_the_first_frame() {
        let mut out = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(1000, 500)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        let thumbs = thumbnails(out.get_ref(), PIXELS).unwrap();
        assert_eq!(thumbs.iter().map(|t| t.0).collect::<Vec<_>>(), THUMB_WIDTHS);
        for ((width, bytes), expected) in thumbs.iter().zip([(320, 160), (640, 320)]) {
            let info = check(bytes, &FileRules::default()).unwrap();
            assert_eq!(
                (info.mime, info.width, info.height),
                ("image/jpeg", expected.0, expected.1),
                "{width}"
            );
        }
        // Transparency becomes white, not black.
        let pixel = image::load_from_memory(&thumbs[0].1).unwrap().to_rgb8()[(5, 5)];
        assert!(pixel.0.iter().all(|&c| c > 240), "{pixel:?}");
        // Small pictures are not enlarged; animations use their first frame.
        let small = thumbnails(&raster_fixture(ImageFormat::Png, 10), PIXELS).unwrap();
        assert_eq!(check(&small[1].1, &FileRules::default()).unwrap().width, 10);
        let first = thumbnails(&animated_png(), PIXELS).unwrap();
        assert_eq!(check(&first[0].1, &FileRules::default()).unwrap().width, 2);
        assert!(thumbnails(b"not an image", PIXELS).is_err());
    }

    #[test]
    fn saving_stores_the_original_and_thumbnails_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = MediaStore::new(dir.path());
        let options = ProcessOptions {
            max_pixels: PIXELS,
            reencode: false,
        };
        let bmp = raster_fixture(ImageFormat::Bmp, 600);
        let processed = process(&bmp, &FileRules::default(), options).unwrap();
        store.save(&processed, PIXELS).unwrap();
        assert!(store.is_complete(&processed.sha256, "png").unwrap());
        let original = store.resolve(&original_path(&processed.sha256, "png").unwrap());
        assert_eq!(std::fs::read(&original).unwrap(), processed.bytes);
        let before = std::fs::metadata(&original).unwrap().modified().unwrap();
        store.save(&processed, PIXELS).unwrap();
        assert_eq!(
            std::fs::metadata(&original).unwrap().modified().unwrap(),
            before
        );
    }

    #[test]
    fn small_pictures_are_uploaded_as_they_are() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            assert!(
                search_copy(&raster_fixture(format, 3), PIXELS)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(search_copy(&gif(2), PIXELS).unwrap().is_none());
    }

    #[test]
    fn large_pictures_get_a_smaller_jpeg_copy_for_search() {
        let mut out = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(4000, 600)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        let copy = search_copy(out.get_ref(), PIXELS).unwrap().unwrap();
        let info = check(&copy, &FileRules::default()).unwrap();
        assert_eq!(
            (info.mime, info.width, info.height),
            ("image/jpeg", 1600, 240)
        );
        // Transparency is flattened onto white, not black.
        let pixel = image::load_from_memory(&copy).unwrap().to_rgb8()[(10, 10)];
        assert!(pixel.0.iter().all(|&c| c > 240), "{pixel:?}");
        // BMP is uncompressed, so even a small one is re-encoded.
        let bmp = search_copy(&raster_fixture(ImageFormat::Bmp, 3), PIXELS)
            .unwrap()
            .unwrap();
        assert_eq!(image::guess_format(&bmp).unwrap(), ImageFormat::Jpeg);
        assert!(search_copy(b"not an image", PIXELS).is_err());
    }
}
