//! Pure-Rust RGBA region cropping and PNG/JPEG encoding/decoding pipeline.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits};

use crate::error::CaptureError;
use crate::types::{CaptureFormat, CaptureFrame, CaptureRegion, RawRgbaFrame};

/// Maximum uncompressed RGBA8 frame buffer size accepted by both encoding and decoding (256 MiB).
pub const MAX_FRAME_RGBA_BYTES: usize = 256 * 1024 * 1024;
const DECODER_SCRATCH_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

fn validate_frame_dimensions(width: u32, height: u32) -> Result<usize, CaptureError> {
    if width == 0 || height == 0 {
        return Err(CaptureError::InvalidInput(
            "capture frame dimensions must be non-zero".to_owned(),
        ));
    }
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| CaptureError::InvalidInput("frame byte size overflows usize".to_owned()))?;
    if expected > MAX_FRAME_RGBA_BYTES {
        return Err(CaptureError::InvalidInput(format!(
            "frame RGBA size {expected} bytes ({width}x{height}) exceeds maximum supported limit of {MAX_FRAME_RGBA_BYTES} bytes"
        )));
    }
    Ok(expected)
}

/// Validates that `frame` has non-zero dimensions, fits within [`MAX_FRAME_RGBA_BYTES`],
/// and has exact straight RGBA8 byte length.
pub fn validate_raw_frame(frame: &RawRgbaFrame) -> Result<(), CaptureError> {
    let expected = validate_frame_dimensions(frame.width, frame.height)?;
    if frame.pixels.len() != expected {
        return Err(CaptureError::InvalidInput(format!(
            "RGBA buffer length {} does not match {}x{}x4 ({expected})",
            frame.pixels.len(),
            frame.width,
            frame.height
        )));
    }
    Ok(())
}

/// Validates that `region` is non-zero, does not overflow `u32`, and that the smallest frame
/// able to contain `region` (`(x + width) x (y + height)`) fits within [`MAX_FRAME_RGBA_BYTES`].
pub fn validate_region_pre_capture(region: CaptureRegion) -> Result<CaptureRegion, CaptureError> {
    let valid = validate_region(u32::MAX, u32::MAX, region)?;
    let min_width = valid.x + valid.width;
    let min_height = valid.y + valid.height;
    validate_frame_dimensions(min_width, min_height)?;
    Ok(valid)
}

/// Validates that `region` is non-zero and strictly inside `frame_width x frame_height`.
pub fn validate_region(
    frame_width: u32,
    frame_height: u32,
    region: CaptureRegion,
) -> Result<CaptureRegion, CaptureError> {
    if region.width == 0 || region.height == 0 {
        return Err(CaptureError::InvalidInput(
            "capture region width and height must be non-zero".to_owned(),
        ));
    }
    let right = region
        .x
        .checked_add(region.width)
        .ok_or_else(|| CaptureError::InvalidInput("capture region x + width overflows u32".to_owned()))?;
    let bottom = region
        .y
        .checked_add(region.height)
        .ok_or_else(|| CaptureError::InvalidInput("capture region y + height overflows u32".to_owned()))?;
    if right > frame_width || bottom > frame_height {
        return Err(CaptureError::InvalidInput(format!(
            "capture region ({}, {}, {}x{}) exceeds frame bounds {}x{}",
            region.x, region.y, region.width, region.height, frame_width, frame_height
        )));
    }
    Ok(region)
}

/// Clamps `region` to `frame_width x frame_height`, rejecting zero dimensions or origins
/// entirely outside the frame.
pub fn clamp_region(
    frame_width: u32,
    frame_height: u32,
    region: CaptureRegion,
) -> Result<CaptureRegion, CaptureError> {
    if region.width == 0 || region.height == 0 {
        return Err(CaptureError::InvalidInput(
            "capture region width and height must be non-zero".to_owned(),
        ));
    }
    if region.x >= frame_width || region.y >= frame_height {
        return Err(CaptureError::InvalidInput(format!(
            "capture region origin ({}, {}) is outside frame bounds {}x{}",
            region.x, region.y, frame_width, frame_height
        )));
    }
    let clamped_w = region.width.min(frame_width - region.x);
    let clamped_h = region.height.min(frame_height - region.y);
    Ok(CaptureRegion {
        x: region.x,
        y: region.y,
        width: clamped_w,
        height: clamped_h,
    })
}

/// Crops `frame` to `region` after validating frame invariants and strict region bounds.
pub fn crop_rgba(frame: &RawRgbaFrame, region: CaptureRegion) -> Result<RawRgbaFrame, CaptureError> {
    validate_raw_frame(frame)?;
    let valid = validate_region(frame.width, frame.height, region)?;

    let src_stride = frame.width as usize * 4;
    let dst_stride = valid.width as usize * 4;
    let mut cropped = Vec::with_capacity(dst_stride * valid.height as usize);
    let x_byte = valid.x as usize * 4;

    for row in 0..valid.height as usize {
        let src_row_start = (valid.y as usize + row) * src_stride + x_byte;
        let src_row_end = src_row_start + dst_stride;
        cropped.extend_from_slice(&frame.pixels[src_row_start..src_row_end]);
    }

    Ok(RawRgbaFrame {
        width: valid.width,
        height: valid.height,
        pixels: cropped,
        timestamp_ms: frame.timestamp_ms,
    })
}

/// Encodes `frame` into `format` (`png`, `jpeg`, or straight `rgba`).
pub fn encode_frame(frame: &RawRgbaFrame, format: CaptureFormat) -> Result<CaptureFrame, CaptureError> {
    validate_raw_frame(frame)?;
    let bytes = match format {
        CaptureFormat::Rgba => frame.pixels.clone(),
        CaptureFormat::Png => {
            let mut out = Vec::new();
            let encoder = PngEncoder::new(&mut out);
            encoder
                .write_image(&frame.pixels, frame.width, frame.height, ExtendedColorType::Rgba8)
                .map_err(|err| CaptureError::Encode(format!("PNG encode failed: {err}")))?;
            out
        },
        CaptureFormat::Jpeg => {
            let rgb = rgba_to_rgb(&frame.pixels);
            let mut out = Vec::new();
            let encoder = JpegEncoder::new_with_quality(&mut out, 90);
            encoder
                .write_image(&rgb, frame.width, frame.height, ExtendedColorType::Rgb8)
                .map_err(|err| CaptureError::Encode(format!("JPEG encode failed: {err}")))?;
            out
        },
    };

    Ok(CaptureFrame {
        width: frame.width,
        height: frame.height,
        format,
        bytes,
        timestamp_ms: frame.timestamp_ms,
    })
}

fn decode_max_alloc_bytes(expected_rgba_bytes: usize) -> u64 {
    (expected_rgba_bytes as u64)
        .saturating_mul(2)
        .saturating_add(DECODER_SCRATCH_HEADROOM_BYTES)
}

fn probe_limits_for_frame(expected_rgba_bytes: usize) -> Limits {
    let mut limits = Limits::default();
    let decode_budget = decode_max_alloc_bytes(expected_rgba_bytes);
    limits.max_alloc = Some(limits.max_alloc.unwrap_or(0).max(decode_budget));
    limits
}

/// Decodes a [`CaptureFrame`] into `(width, height, straight_rgba8)`.
pub fn decode_to_rgba(frame: &CaptureFrame) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    let expected_rgba_bytes = validate_frame_dimensions(frame.width, frame.height)?;
    match frame.format {
        CaptureFormat::Rgba => {
            let raw = RawRgbaFrame {
                width: frame.width,
                height: frame.height,
                pixels: frame.bytes.clone(),
                timestamp_ms: frame.timestamp_ms,
            };
            validate_raw_frame(&raw)?;
            Ok((raw.width, raw.height, raw.pixels))
        },
        CaptureFormat::Png | CaptureFormat::Jpeg => {
            let expected_format = match frame.format {
                CaptureFormat::Png => ImageFormat::Png,
                CaptureFormat::Jpeg => ImageFormat::Jpeg,
                CaptureFormat::Rgba => unreachable!(),
            };
            let mut probe_reader = ImageReader::new(Cursor::new(&frame.bytes))
                .with_guessed_format()
                .map_err(|err| CaptureError::Encode(format!("image format probe failed: {err}")))?;
            if let Some(detected) = probe_reader.format()
                && detected != expected_format
            {
                return Err(CaptureError::InvalidInput(format!(
                    "capture frame format {:?} does not match detected image format {:?}",
                    frame.format, detected
                )));
            }
            probe_reader.limits(probe_limits_for_frame(expected_rgba_bytes));
            let (header_w, header_h) = probe_reader
                .into_dimensions()
                .map_err(|err| CaptureError::Encode(format!("image decode failed: {err}")))?;
            if header_w == 0 || header_h == 0 {
                return Err(CaptureError::InvalidInput("decoded image has zero dimension".to_owned()));
            }
            if header_w != frame.width || header_h != frame.height {
                return Err(CaptureError::InvalidInput(format!(
                    "capture frame dimensions {}x{} do not match decoded image dimensions {header_w}x{header_h}",
                    frame.width, frame.height
                )));
            }

            let mut limits = Limits::default();
            limits.max_image_width = Some(frame.width);
            limits.max_image_height = Some(frame.height);
            // Allow up to 2x RGBA8 bytes for intermediate 16-bit RGBA16 PNG decoding plus scratch headroom,
            // while still enforcing the 256 MiB RGBA8 output bound checked above.
            limits.max_alloc = Some(decode_max_alloc_bytes(expected_rgba_bytes));

            let mut reader = ImageReader::with_format(Cursor::new(&frame.bytes), expected_format);
            reader.limits(limits);
            let decoded = reader
                .decode()
                .map_err(|err| CaptureError::Encode(format!("image decode failed: {err}")))?;
            let rgba = decoded.to_rgba8();
            let (w, h) = rgba.dimensions();
            if w != frame.width || h != frame.height {
                return Err(CaptureError::InvalidInput(format!(
                    "capture frame dimensions {}x{} do not match decoded image dimensions {w}x{h}",
                    frame.width, frame.height
                )));
            }
            Ok((w, h, rgba.into_raw()))
        },
    }
}

fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    rgb
}

#[cfg(test)]
mod decode_limit_tests {
    use super::*;

    #[test]
    fn probe_limits_cover_576mib_rgba16_budget_and_keep_default_floor() {
        let max_frame_probe = probe_limits_for_frame(MAX_FRAME_RGBA_BYTES);
        assert_eq!(max_frame_probe.max_alloc, Some(576 * 1024 * 1024));

        let small_frame_probe = probe_limits_for_frame(16 * 16 * 4);
        assert_eq!(small_frame_probe.max_alloc, Limits::default().max_alloc);
    }
}
