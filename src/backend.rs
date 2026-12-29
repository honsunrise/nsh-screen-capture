//! Host-registered screen capture backend trait (mirroring `nsh-extra`'s `CameraBackend` pattern).

use std::sync::{Arc, RwLock};

use crate::error::CaptureError;
use crate::types::{CapturePermissionStatus, CaptureSource, CaptureSourceKind, RawRgbaFrame};

/// Native component identifier for optional host-owned live preview views.
pub const PREVIEW_COMPONENT_NAME: &str = "nsh-screen-capture.preview";

/// Platform or host-embedding screen capture backend.
///
/// Root `nsh-screen-capture` invokes the installed backend when present (`crates/linux`
/// PipeWire, `crates/apple` ScreenCaptureKit, `crates/windows` Windows.Graphics.Capture).
pub trait ScreenCaptureBackend: Send + Sync {
    /// Returns whether capture is currently available on this host.
    fn available(&self) -> bool;

    /// Returns the OS screen capture permission status.
    fn permission_status(&self) -> CapturePermissionStatus;

    /// Enumerates displays/windows available for capture.
    fn list_sources(&self) -> Result<Vec<CaptureSource>, CaptureError>;

    /// Captures a single straight RGBA8 frame from the target source.
    ///
    /// When `kind` is `None`, backends infer the target kind from `source_id` when present,
    /// or default to [`CaptureSourceKind::Display`] when both are omitted.
    fn capture_raw(
        &self,
        source_id: Option<&str>,
        kind: Option<CaptureSourceKind>,
        include_cursor: bool,
    ) -> Result<RawRgbaFrame, CaptureError>;
}

static BACKEND: RwLock<Option<Arc<dyn ScreenCaptureBackend>>> = RwLock::new(None);

/// Installs or clears the process-wide [`ScreenCaptureBackend`].
pub fn set_backend(backend: Option<Arc<dyn ScreenCaptureBackend>>) {
    let previous = {
        let mut guard = BACKEND.write().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, backend)
    };
    drop(previous);
}

/// Returns the currently installed [`ScreenCaptureBackend`], if any.
pub fn backend() -> Option<Arc<dyn ScreenCaptureBackend>> {
    BACKEND.read().unwrap_or_else(|e| e.into_inner()).clone()
}
