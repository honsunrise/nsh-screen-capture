//! Reactive `CapturePreview` NSH component rendering [`CaptureFrame`] buffers.

use nsh_core::JsonValue;
use nsh_core::element::ImageSrc;
use nsh_core::prelude::*;

use crate::error::CaptureError;
use crate::image_pipeline::decode_to_rgba;
use crate::types::{CaptureFormat, CaptureFrame};

/// Conservative maximum single-axis bitmap dimension used when preparing [`ImageSrc::rgba`]
/// frames for `CapturePreview` on Windows (matching `nsh-platform-windows`'s `MAX_DIMENSION`).
pub const WINDOWS_PREVIEW_MAX_DIMENSION: u32 = 8192;

/// Decodes `frame` to straight RGBA8 and, when `max_dim` is `Some(limit)`, proportionally
/// downscales the pixel buffer so both axes fit within `limit`.
pub fn decode_preview_rgba(
    frame: &CaptureFrame,
    max_dim: Option<u32>,
) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    let (w, h, pixels) = decode_to_rgba(frame)?;
    match max_dim {
        Some(limit) if w > limit || h > limit => downscale_rgba_to_max_dimension(w, h, &pixels, limit),
        _ => Ok((w, h, pixels)),
    }
}

/// Props for [`CapturePreview`].
#[derive(Debug, Clone, PartialEq, Props)]
pub struct CapturePreviewProps {
    /// Captured frame to display (`None` renders an empty placeholder).
    pub frame: Prop<Option<CaptureFrame>>,
    /// Optional explicit layout width in points.
    pub width: Prop<Option<u32>>,
    /// Optional explicit layout height in points.
    pub height: Prop<Option<u32>>,
}

/// Displays a [`CaptureFrame`] (`rgba`, `png`, or `jpeg`) inside Native Shell layout
/// via `ImageSrc::rgba`.
#[component]
pub fn CapturePreview(props: CapturePreviewProps, _cx: Scope<NoEvent>) -> impl IntoElement {
    #[cfg(windows)]
    const PREVIEW_MAX_DIM: Option<u32> = Some(WINDOWS_PREVIEW_MAX_DIMENSION);
    #[cfg(not(windows))]
    const PREVIEW_MAX_DIM: Option<u32> = None;

    let frame = props.frame;
    let width = props.width;
    let height = props.height;

    let img = image(move || match frame.get() {
        Some(f) => match decode_preview_rgba(&f, PREVIEW_MAX_DIM) {
            Ok((w, h, pixels)) => ImageSrc::rgba(w, h, pixels),
            Err(_) => ImageSrc::from(""),
        },
        None => ImageSrc::from(""),
    })
    .w(move || {
        width
            .get()
            .map(|w| Length::from(px(w as f32)))
            .unwrap_or_else(auto)
    })
    .h(move || {
        height
            .get()
            .map(|h| Length::from(px(h as f32)))
            .unwrap_or_else(auto)
    });

    view().child(img)
}

/// Parses a JSON `frame` property payload and decodes it to `(width, height, straight_rgba8)`.
///
/// Accepts both JS camelCase (`timestampMs`) and Rust snake_case (`timestamp_ms`) timestamps,
/// and supports three `bytes` representations:
/// - a JSON array of byte integers (`[137, 80, ...]`);
/// - a contiguous numeric-keyed JSON object (`{"0": 137, "1": 80, ...}`), matching how
///   `nsh-js` serializes `Uint8Array` values into native component JSON props;
/// - a standard RFC 4648 base64-encoded string, allowing larger frames to bypass NSH's
///   `1 << 20` per-prop JSON entry limit.
pub fn decode_frame_prop(value: &JsonValue) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    let obj = value
        .as_object()
        .ok_or_else(|| CaptureError::InvalidInput("frame prop must be a JSON object".to_owned()))?;
    let width = obj
        .get("width")
        .and_then(JsonValue::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| CaptureError::InvalidInput("frame prop missing valid u32 `width`".to_owned()))?;
    let height = obj
        .get("height")
        .and_then(JsonValue::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| CaptureError::InvalidInput("frame prop missing valid u32 `height`".to_owned()))?;
    let format = match obj.get("format").and_then(JsonValue::as_str) {
        Some("png") => CaptureFormat::Png,
        Some("jpeg") => CaptureFormat::Jpeg,
        Some("rgba") => CaptureFormat::Rgba,
        _ => {
            return Err(CaptureError::InvalidInput(
                "frame prop `format` must be `png`, `jpeg`, or `rgba`".to_owned(),
            ));
        },
    };
    let raw_bytes = obj
        .get("bytes")
        .ok_or_else(|| CaptureError::InvalidInput("frame prop missing `bytes`".to_owned()))?;
    let bytes = decode_frame_bytes(raw_bytes)?;
    let timestamp_ms = obj
        .get("timestampMs")
        .or_else(|| obj.get("timestamp_ms"))
        .and_then(JsonValue::as_f64)
        .unwrap_or(0.0);

    let frame = CaptureFrame {
        width,
        height,
        format,
        bytes,
        timestamp_ms,
    };
    decode_to_rgba(&frame)
}

fn decode_frame_bytes(value: &JsonValue) -> Result<Vec<u8>, CaptureError> {
    match value {
        JsonValue::Array(items) => {
            let mut bytes = Vec::with_capacity(items.len());
            for item in items {
                let byte = item.as_u64().and_then(|v| u8::try_from(v).ok()).ok_or_else(|| {
                    CaptureError::InvalidInput("frame prop `bytes` array must contain u8 values".to_owned())
                })?;
                bytes.push(byte);
            }
            Ok(bytes)
        },
        JsonValue::Object(map) => {
            let len = map.len();
            let mut bytes = vec![0u8; len];
            let mut seen = vec![false; len];
            for (key, val) in map {
                let is_canonical_index = key == "0"
                    || (!key.starts_with('0') && !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()));
                if !is_canonical_index {
                    return Err(CaptureError::InvalidInput(format!(
                        "frame prop `bytes` object key `{key}` is not a valid array index"
                    )));
                }
                let idx = key.parse::<usize>().map_err(|_| {
                    CaptureError::InvalidInput(format!(
                        "frame prop `bytes` object key `{key}` overflows usize"
                    ))
                })?;
                if idx >= len || seen[idx] {
                    return Err(CaptureError::InvalidInput(format!(
                        "frame prop `bytes` object indices must be contiguous 0..{len}"
                    )));
                }
                let byte = val.as_u64().and_then(|v| u8::try_from(v).ok()).ok_or_else(|| {
                    CaptureError::InvalidInput(
                        "frame prop `bytes` object values must be u8 integers".to_owned(),
                    )
                })?;
                bytes[idx] = byte;
                seen[idx] = true;
            }
            Ok(bytes)
        },
        JsonValue::String(encoded) => decode_base64(encoded),
        _ => Err(CaptureError::InvalidInput(
            "frame prop `bytes` must be a byte array, contiguous indexed object, or base64 string".to_owned(),
        )),
    }
}

fn base64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_base64(input: &str) -> Result<Vec<u8>, CaptureError> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if !cleaned.len().is_multiple_of(4) {
        return Err(CaptureError::InvalidInput(
            "frame prop base64 `bytes` length must be a multiple of 4".to_owned(),
        ));
    }

    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let total_chunks = cleaned.len() / 4;
    for (chunk_idx, chunk) in cleaned.as_chunks::<4>().0.iter().enumerate() {
        let is_last = chunk_idx + 1 == total_chunks;
        let a = base64_val(chunk[0])
            .ok_or_else(|| CaptureError::InvalidInput("invalid base64 character in `bytes`".to_owned()))?;
        let b = base64_val(chunk[1])
            .ok_or_else(|| CaptureError::InvalidInput("invalid base64 character in `bytes`".to_owned()))?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') => {
                if !is_last || (b & 0x0f) != 0 {
                    return Err(CaptureError::InvalidInput("invalid base64 padding in `bytes`".to_owned()));
                }
                out.push((a << 2) | (b >> 4));
            },
            (c_byte, b'=') => {
                let c = base64_val(c_byte).ok_or_else(|| {
                    CaptureError::InvalidInput("invalid base64 character in `bytes`".to_owned())
                })?;
                if !is_last || (c & 0x03) != 0 {
                    return Err(CaptureError::InvalidInput("invalid base64 padding in `bytes`".to_owned()));
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            },
            (b'=', _) => {
                return Err(CaptureError::InvalidInput("invalid base64 padding in `bytes`".to_owned()));
            },
            (c_byte, d_byte) => {
                let c = base64_val(c_byte).ok_or_else(|| {
                    CaptureError::InvalidInput("invalid base64 character in `bytes`".to_owned())
                })?;
                let d = base64_val(d_byte).ok_or_else(|| {
                    CaptureError::InvalidInput("invalid base64 character in `bytes`".to_owned())
                })?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            },
        }
    }
    Ok(out)
}

/// Proportionally downscales a packed 4-byte-per-pixel buffer (`RGBA8` or `BGRA8`) so both
/// dimensions fit within `max_dim`, preserving aspect ratio. Returns a clone unchanged when
/// already within bounds.
pub fn downscale_rgba_to_max_dimension(
    width: u32,
    height: u32,
    pixels: &[u8],
    max_dim: u32,
) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    if width == 0 || height == 0 || max_dim == 0 {
        return Err(CaptureError::InvalidInput(
            "preview dimensions and maximum texture dimension must be non-zero".to_owned(),
        ));
    }
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| CaptureError::InvalidInput("preview pixel size overflows usize".to_owned()))?;
    if pixels.len() != expected {
        return Err(CaptureError::InvalidInput(format!(
            "preview buffer length {} does not match {}x{}x4 ({expected})",
            pixels.len(),
            width,
            height
        )));
    }
    if width <= max_dim && height <= max_dim {
        return Ok((width, height, pixels.to_vec()));
    }

    let (dst_w, dst_h) = if width >= height {
        let dw = max_dim;
        let dh = ((u64::from(height) * u64::from(max_dim) + u64::from(width) / 2) / u64::from(width))
            .clamp(1, u64::from(max_dim)) as u32;
        (dw, dh)
    } else {
        let dh = max_dim;
        let dw = ((u64::from(width) * u64::from(max_dim) + u64::from(height) / 2) / u64::from(height))
            .clamp(1, u64::from(max_dim)) as u32;
        (dw, dh)
    };

    let src_w = width as usize;
    let dst_w_usize = dst_w as usize;
    let dst_h_usize = dst_h as usize;
    let mut out = Vec::with_capacity(dst_w_usize * dst_h_usize * 4);
    for dy in 0..dst_h_usize {
        let sy = ((dy as u64 * u64::from(height)) / u64::from(dst_h)) as usize;
        let src_row = sy * src_w * 4;
        for dx in 0..dst_w_usize {
            let sx = ((dx as u64 * u64::from(width)) / u64::from(dst_w)) as usize;
            let idx = src_row + sx * 4;
            out.extend_from_slice(&pixels[idx..idx + 4]);
        }
    }
    Ok((dst_w, dst_h, out))
}
