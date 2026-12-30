//! Pure-Rust cross-platform screen, window, and region capture core (`libscreencap`).
//!
//! Provides an RGBA/PNG/JPEG cropping and encoding pipeline, Linux `xdg-desktop-portal`
//! ScreenCast probing and session helpers via `zbus`, typed capture errors and payloads,
//! and a [`ScreenCaptureBackend`] hook for platform adapters.
//!
//! By default, `libscreencap` has zero `nsh-core` dependency and can be embedded in any
//! Rust library, CLI, or service. Enabling the optional `nsh` feature derives Native Shell
//! `JsObject` / `PropEnum` bindings and `From<CaptureError> for JsError`.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod backend;
pub mod error;
pub mod image_pipeline;
#[cfg(target_os = "linux")]
pub mod portal;
pub mod types;

pub use backend::{PREVIEW_COMPONENT_NAME, ScreenCaptureBackend, backend, set_backend};
pub use error::{CaptureError, ERR_ACCESS_DENIED, ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_TIMED_OUT};
pub use image_pipeline::{
    MAX_FRAME_RGBA_BYTES, clamp_region, crop_rgba, decode_to_rgba, encode_frame, validate_raw_frame,
    validate_region, validate_region_pre_capture,
};
pub use types::{
    CaptureFileResult, CaptureFormat, CaptureFrame, CaptureOptions, CapturePermissionStatus, CaptureRegion,
    CaptureSource, CaptureSourceKind, RawRgbaFrame, ResolvedCaptureOptions,
};

/// Resolves the currently installed [`ScreenCaptureBackend`], returning a diagnostic
/// [`CaptureError::Unavailable`] error when none is registered.
pub fn active_backend() -> Result<std::sync::Arc<dyn ScreenCaptureBackend>, CaptureError> {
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

/// Lists available display and window capture sources from the active backend.
pub fn list_sources() -> Result<Vec<CaptureSource>, CaptureError> {
    let backend = active_backend()?;
    backend.list_sources()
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
