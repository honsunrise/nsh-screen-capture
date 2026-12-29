//! Cross-platform screen, window, and region capture module (`nsh-screen-capture`).
//!
//! Provides NSH module bindings (`ScreenCapture`), an RGBA/PNG/JPEG cropping & encoding
//! pipeline, Linux `xdg-desktop-portal` ScreenCast probing via `zbus`, a reactive
//! `CapturePreview` component, and a [`ScreenCaptureBackend`] hook for `[workspace]`-isolated
//! OS-SDK adapters (`crates/linux`, `crates/apple`, `crates/windows`).

#![deny(missing_docs)]

pub mod backend;
pub mod error;
pub mod image_pipeline;
#[cfg(target_os = "linux")]
pub mod portal;
pub mod preview;
pub mod types;

pub use backend::{PREVIEW_COMPONENT_NAME, ScreenCaptureBackend, backend, set_backend};
pub use error::CaptureError;
pub use image_pipeline::{
    MAX_FRAME_RGBA_BYTES, authorize_output_path, clamp_region, crop_rgba, decode_to_rgba,
    encode_and_write_frame, encode_frame, validate_raw_frame, validate_region,
};
use nsh_core::element::{JsError, System, module};
pub use preview::{
    CapturePreview, CapturePreviewProps, WINDOWS_PREVIEW_MAX_DIMENSION, decode_frame_prop,
    decode_preview_rgba, downscale_rgba_to_max_dimension,
};
pub use types::{
    CaptureFileResult, CaptureFormat, CaptureFrame, CaptureOptions, CapturePermissionStatus, CaptureRegion,
    CaptureSource, CaptureSourceKind, RawRgbaFrame, ResolvedCaptureOptions,
};

fn active_backend() -> Result<std::sync::Arc<dyn ScreenCaptureBackend>, CaptureError> {
    if let Some(b) = backend() {
        return Ok(b);
    }
    #[cfg(target_os = "linux")]
    {
        let probe = portal::probe_screencast_portal();
        if probe.available {
            return Err(CaptureError::Unavailable(
                "xdg-desktop-portal ScreenCast is available on D-Bus, but no PipeWire stream adapter (`nsh-screen-capture-linux`) is registered"
                    .to_owned(),
            ));
        }
        Err(CaptureError::Unavailable(probe.reason.unwrap_or_else(|| {
            "xdg-desktop-portal ScreenCast is unavailable on this session".to_owned()
        })))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(CaptureError::Unavailable(
            "no native screen capture adapter is registered for this platform".to_owned(),
        ))
    }
}

/// Checks whether a registered screen capture backend is available on the current host.
///
/// On Linux, use [`portal::probe_screencast_portal`] directly to diagnose whether
/// `org.freedesktop.portal.ScreenCast` is reachable independently of backend registration.
pub fn is_capture_available() -> bool {
    backend().is_some_and(|b| b.available())
}

/// Queries screen capture permission status.
pub fn query_permission_status() -> CapturePermissionStatus {
    if let Some(b) = backend() {
        return b.permission_status();
    }
    #[cfg(target_os = "linux")]
    {
        if portal::probe_screencast_portal().available {
            CapturePermissionStatus::NotDetermined
        } else {
            CapturePermissionStatus::Unavailable
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        CapturePermissionStatus::Unavailable
    }
}

/// Executes a single capture using `resolved` options.
pub fn capture_with_options(resolved: &ResolvedCaptureOptions) -> Result<CaptureFrame, CaptureError> {
    if let Some(region) = resolved.region {
        image_pipeline::validate_region_pre_capture(region)?;
    }
    let backend = active_backend()?;
    let raw = backend.capture_raw(resolved.source_id.as_deref(), resolved.kind, resolved.include_cursor)?;
    let cropped;
    let target = match resolved.region {
        Some(region) => {
            cropped = crop_rgba(&raw, region)?;
            &cropped
        },
        None => &raw,
    };
    encode_frame(target, resolved.format)
}

/// Screen, display, window, and region capture API exposed to NSH JS/TSX apps.
#[module]
pub struct ScreenCapture;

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
        let backend = active_backend().map_err(JsError::from)?;
        backend.list_sources().map_err(JsError::from)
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
#[nsh_core::prelude::native_module("nsh-screen-capture")]
fn native(registry: &mut nsh_core::prelude::Registry) {
    registry.module::<ScreenCapture>().register::<CapturePreview>();
}
