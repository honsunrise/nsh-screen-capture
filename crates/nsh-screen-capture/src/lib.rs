//! Cross-platform screen, window, and region capture module (`nsh-screen-capture`), backed by [`libscreencap`].
//!
//! Re-exports the pure-Rust [`libscreencap`] capture core, RGBA/PNG/JPEG cropping & encoding
//! pipeline, Linux `xdg-desktop-portal` ScreenCast probing via `zbus`, and
//! [`ScreenCaptureBackend`] hook for `[workspace]`-isolated OS-SDK adapters (`crates/linux`,
//! `crates/apple`, `crates/windows`), while providing Native Shell (`nshm`) bindings
//! (`ScreenCapture`), capability-checked atomic file output, and the reactive
//! `CapturePreview` component.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub use libscreencap::{backend, error};
pub mod image_pipeline;
#[cfg(target_os = "linux")]
pub use libscreencap::portal;
#[cfg(feature = "nsh")]
pub mod preview;
#[cfg(feature = "nsh")]
pub use image_pipeline::{authorize_output_path, encode_and_write_frame};
pub use libscreencap::{
    CaptureError, CaptureFileResult, CaptureFormat, CaptureFrame, CaptureOptions, CapturePermissionStatus,
    CaptureRegion, CaptureSource, CaptureSourceKind, ERR_ACCESS_DENIED, ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,
    ERR_TIMED_OUT, MAX_FRAME_RGBA_BYTES, PREVIEW_COMPONENT_NAME, RawRgbaFrame, ResolvedCaptureOptions,
    ScreenCaptureBackend, active_backend, capture_with_options, clamp_region, crop_rgba, decode_to_rgba,
    encode_frame, is_capture_available, list_sources, query_permission_status, set_backend, types,
    validate_raw_frame, validate_region,
};
#[cfg(feature = "nsh")]
use nsh_core::element::{JsError, System, module};
#[cfg(feature = "nsh")]
pub use preview::{
    CapturePreview, CapturePreviewProps, WINDOWS_PREVIEW_MAX_DIMENSION, decode_frame_prop,
    decode_preview_rgba, downscale_rgba_to_max_dimension,
};

/// Screen, display, window, and region capture API exposed to NSH JS/TSX apps.
#[cfg(feature = "nsh")]
#[module]
pub struct ScreenCapture;

#[cfg(feature = "nsh")]
#[module]
impl ScreenCapture {
    /// Returns whether a registered screen capture backend is available.
    pub fn available() -> bool {
        is_capture_available()
    }

    /// Returns the OS screen recording permission status.
    pub fn permission_status(_sys: System) -> Result<CapturePermissionStatus, JsError> {
        Ok(query_permission_status())
    }

    /// Lists available display and window capture sources.
    pub fn list_sources(_sys: System) -> Result<Vec<CaptureSource>, JsError> {
        libscreencap::list_sources().map_err(JsError::from)
    }

    /// Captures a single frame with optional region cropping and format encoding.
    pub fn capture_once(options: Option<CaptureOptions>, _sys: System) -> Result<CaptureFrame, JsError> {
        let resolved = ResolvedCaptureOptions::from_options(options);
        capture_with_options(&resolved).map_err(JsError::from)
    }

    /// Captures a single frame and writes it atomically to `path` (requires `capabilities.fs.write`).
    pub fn capture_to_file(
        path: String,
        options: Option<CaptureOptions>,
        sys: System,
    ) -> Result<CaptureFileResult, JsError> {
        let _authorized =
            image_pipeline::authorize_output_path_with_retry(&path, &sys).map_err(JsError::from)?;
        let resolved = ResolvedCaptureOptions::from_options(options);
        if let Some(region) = resolved.region {
            image_pipeline::validate_region_pre_capture(region).map_err(JsError::from)?;
        }
        let backend = active_backend().map_err(JsError::from)?;
        let raw = backend
            .capture_raw(resolved.source_id.as_deref(), resolved.kind, resolved.include_cursor)
            .map_err(JsError::from)?;
        encode_and_write_frame(&raw, resolved.region, resolved.format, &path, &sys).map_err(JsError::from)
    }
}

/// Native Shell (`nshm`) entry point exporting `ScreenCapture` and `CapturePreview` under `"nsh-screen-capture"`.
#[cfg(feature = "nsh")]
#[nsh_core::prelude::native_module("nsh-screen-capture")]
fn native(registry: &mut nsh_core::prelude::Registry) {
    registry.module::<ScreenCapture>().register::<CapturePreview>();
}
