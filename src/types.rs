//! Public capture types and resolved option structures for `libscreencap`.

use serde::{Deserialize, Serialize};

/// Kind of screen capture target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::PropEnum))]
#[serde(rename_all = "camelCase")]
pub enum CaptureSourceKind {
    /// Capture a physical or virtual display monitor.
    #[default]
    Display,
    /// Capture an application window.
    Window,
    /// Capture a rectangular region on a display.
    Region,
}

/// OS screen-recording permission state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::PropEnum))]
#[serde(rename_all = "camelCase")]
pub enum CapturePermissionStatus {
    /// Screen capture permission has been granted.
    Granted,
    /// Screen capture permission has been explicitly denied.
    Denied,
    /// Permission has not yet been requested from the user.
    #[default]
    NotDetermined,
    /// Permission is restricted by system policy.
    Restricted,
    /// No capture backend or display session is available.
    Unavailable,
}

/// Output pixel/image encoding format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::PropEnum))]
#[serde(rename_all = "camelCase")]
pub enum CaptureFormat {
    /// Lossless PNG container bytes.
    #[default]
    Png,
    /// JPEG compressed container bytes.
    Jpeg,
    /// Straight (unpremultiplied) 8-bit RGBA pixels (`width * height * 4` bytes).
    Rgba,
}

/// Rectangular pixel region (`x`, `y`, `width`, `height`) within a captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::JsObject))]
pub struct CaptureRegion {
    /// Horizontal offset in pixels from the left edge.
    pub x: u32,
    /// Vertical offset in pixels from the top edge.
    pub y: u32,
    /// Width of the region in pixels (must be non-zero).
    pub width: u32,
    /// Height of the region in pixels (must be non-zero).
    pub height: u32,
}

/// Metadata describing an available display or window capture source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::JsObject))]
pub struct CaptureSource {
    /// Backend-specific source identifier.
    pub id: String,
    /// Kind of source (`display`, `window`, or `region`).
    pub kind: CaptureSourceKind,
    /// Human-readable display or window title.
    pub title: String,
    /// Pixel width of the source.
    pub width: u32,
    /// Pixel height of the source.
    pub height: u32,
    /// Display scale factor (`1.0` for standard DPI, `2.0` for HiDPI).
    pub scale_factor: f64,
    /// Whether this source is the primary display.
    pub is_primary: bool,
}

/// User-facing options passed to `captureOnce` and `captureToFile`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::JsObject))]
pub struct CaptureOptions {
    /// Optional target source identifier returned by `listSources`.
    pub source_id: Option<String>,
    /// Source kind (`display` by default).
    pub kind: Option<CaptureSourceKind>,
    /// Optional pixel sub-region to crop after capture.
    pub region: Option<CaptureRegion>,
    /// Whether to include the mouse cursor (`false` by default).
    pub include_cursor: Option<bool>,
    /// Output image format (`png` by default).
    pub format: Option<CaptureFormat>,
}

/// Resolved internal capture parameters (explicit values, no hidden defaults).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCaptureOptions {
    /// Optional target source identifier.
    pub source_id: Option<String>,
    /// Optional explicit source kind constraint (`None` allows inferring from `source_id`,
    /// defaulting to [`CaptureSourceKind::Display`] when `source_id` is also omitted).
    pub kind: Option<CaptureSourceKind>,
    /// Optional crop region.
    pub region: Option<CaptureRegion>,
    /// Whether to include the mouse cursor.
    pub include_cursor: bool,
    /// Output image format.
    pub format: CaptureFormat,
}

impl ResolvedCaptureOptions {
    /// Resolves defaults from user-facing [`CaptureOptions`] at the external boundary.
    pub fn from_options(options: Option<CaptureOptions>) -> Self {
        let opts = options.unwrap_or_default();
        Self {
            source_id: opts.source_id,
            kind: opts.kind,
            region: opts.region,
            include_cursor: opts.include_cursor.unwrap_or(false),
            format: opts.format.unwrap_or(CaptureFormat::Png),
        }
    }
}

/// Captured image frame returned to Rust or JS/TSX callers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::JsObject))]
pub struct CaptureFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Payload format (`png`, `jpeg`, or `rgba`).
    pub format: CaptureFormat,
    /// Encoded image bytes or straight RGBA8 pixel buffer.
    pub bytes: Vec<u8>,
    /// Unix epoch timestamp in milliseconds when the frame was captured.
    pub timestamp_ms: f64,
}

/// Result returned after writing a captured frame to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "nsh", derive(nsh_core::element::JsObject))]
pub struct CaptureFileResult {
    /// Canonical written file path.
    pub path: String,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Written image format.
    pub format: CaptureFormat,
    /// Number of bytes written to disk.
    pub bytes_written: u64,
}

/// Straight (unpremultiplied) 8-bit RGBA frame produced by capture backends.
#[derive(Debug, Clone, PartialEq)]
pub struct RawRgbaFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Straight RGBA8 pixels (`width * height * 4` bytes).
    pub pixels: Vec<u8>,
    /// Unix epoch timestamp in milliseconds.
    pub timestamp_ms: f64,
}
