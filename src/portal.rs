//! Linux `xdg-desktop-portal` (`org.freedesktop.portal.ScreenCast`) D-Bus probe and session client.

use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Duration;

use nsh_core::element::codes;
use zbus::zvariant::{OwnedValue, Value};

use crate::error::CaptureError;
use crate::types::CaptureSourceKind;

/// Maximum time allowed for probing the session D-Bus and `ScreenCast` portal properties.
pub const PORTAL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum time allowed for individual D-Bus connection and Portal RPC method calls.
pub const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum time allowed for best-effort `org.freedesktop.portal.Session.Close` cleanup.
pub const PORTAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// D-Bus destination for XDG Desktop Portal.
pub const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
/// D-Bus object path for XDG Desktop Portal.
pub const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
/// D-Bus interface for `org.freedesktop.portal.ScreenCast`.
pub const SCREENCAST_INTERFACE: &str = "org.freedesktop.portal.ScreenCast";
/// D-Bus interface for `org.freedesktop.portal.Request`.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
/// D-Bus interface for `org.freedesktop.portal.Session`.
pub const SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";

/// Portal `sourceId` returned by `listSources` for monitor selection.
pub const PORTAL_MONITOR_SOURCE_ID: &str = "portal:monitor";
/// Portal `sourceId` returned by `listSources` for window selection.
pub const PORTAL_WINDOW_SOURCE_ID: &str = "portal:window";

/// Resolves the `org.freedesktop.portal.ScreenCast.SelectSources` `types` bitmask
/// (`1` = monitor, `2` = window) from an optional `source_id` and optional explicit `kind`.
///
/// Rejects unknown `source_id` values and explicit `kind` values that conflict with `source_id`.
pub fn resolve_portal_source_types(
    source_id: Option<&str>,
    kind: Option<CaptureSourceKind>,
) -> Result<u32, CaptureError> {
    match (source_id, kind) {
        (None, None | Some(CaptureSourceKind::Display | CaptureSourceKind::Region)) => Ok(1),
        (None, Some(CaptureSourceKind::Window)) => Ok(2),
        (
            Some(PORTAL_MONITOR_SOURCE_ID),
            None | Some(CaptureSourceKind::Display | CaptureSourceKind::Region),
        ) => Ok(1),
        (Some(PORTAL_MONITOR_SOURCE_ID), Some(CaptureSourceKind::Window)) => Err(CaptureError::InvalidInput(
            "sourceId `portal:monitor` conflicts with capture kind `window`".to_owned(),
        )),
        (Some(PORTAL_WINDOW_SOURCE_ID), None | Some(CaptureSourceKind::Window)) => Ok(2),
        (Some(PORTAL_WINDOW_SOURCE_ID), Some(CaptureSourceKind::Display)) => Err(CaptureError::InvalidInput(
            "sourceId `portal:window` conflicts with capture kind `display`".to_owned(),
        )),
        (Some(PORTAL_WINDOW_SOURCE_ID), Some(CaptureSourceKind::Region)) => Err(CaptureError::InvalidInput(
            "sourceId `portal:window` conflicts with capture kind `region`".to_owned(),
        )),
        (Some(other), _) => {
            Err(CaptureError::InvalidInput(format!("unknown Linux portal sourceId `{other}`")))
        },
    }
}

/// Result of probing `org.freedesktop.portal.ScreenCast` on the current session bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalProbe {
    /// Whether `org.freedesktop.portal.ScreenCast` is reachable on the session bus.
    pub available: bool,
    /// Portal `version` property when exposed.
    pub version: Option<u32>,
    /// Bitmask of `AvailableSourceTypes` (1 = monitor, 2 = window, 4 = virtual).
    pub available_source_types: Option<u32>,
    /// Diagnostic reason when unavailable.
    pub reason: Option<String>,
}

/// Probes the real D-Bus session bus for `org.freedesktop.portal.ScreenCast`.
pub fn probe_screencast_portal() -> PortalProbe {
    let run_probe = || -> PortalProbe {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(err) => {
                return PortalProbe {
                    available: false,
                    version: None,
                    available_source_types: None,
                    reason: Some(format!("failed to create tokio runtime: {err}")),
                };
            },
        };
        rt.block_on(async { probe_screencast_portal_async().await })
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::spawn(run_probe)
            .join()
            .unwrap_or_else(|_| PortalProbe {
                available: false,
                version: None,
                available_source_types: None,
                reason: Some("portal probe thread panicked".to_owned()),
            });
    }

    run_probe()
}

/// Asynchronous probe of `org.freedesktop.portal.ScreenCast` on the session bus,
/// bounded by [`PORTAL_PROBE_TIMEOUT`].
pub async fn probe_screencast_portal_async() -> PortalProbe {
    let probe_fut = async {
        let conn = match zbus::Connection::session().await {
            Ok(conn) => conn,
            Err(err) => {
                return PortalProbe {
                    available: false,
                    version: None,
                    available_source_types: None,
                    reason: Some(format!("failed to connect to session D-Bus: {err}")),
                };
            },
        };

        let proxy = match zbus::Proxy::new(
            &conn,
            PORTAL_BUS_NAME,
            PORTAL_OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
        )
        .await
        {
            Ok(proxy) => proxy,
            Err(err) => {
                return PortalProbe {
                    available: false,
                    version: None,
                    available_source_types: None,
                    reason: Some(format!("failed to construct D-Bus properties proxy: {err}")),
                };
            },
        };

        let version = proxy
            .call::<_, _, OwnedValue>("Get", &(SCREENCAST_INTERFACE, "version"))
            .await
            .ok()
            .and_then(|v| u32::try_from(v).ok());

        let available_source_types = proxy
            .call::<_, _, OwnedValue>("Get", &(SCREENCAST_INTERFACE, "AvailableSourceTypes"))
            .await
            .ok()
            .and_then(|v| u32::try_from(v).ok());

        if version.is_none() && available_source_types.is_none() {
            return PortalProbe {
                available: false,
                version: None,
                available_source_types: None,
                reason: Some("org.freedesktop.portal.ScreenCast is not active on session D-Bus".to_owned()),
            };
        }

        PortalProbe {
            available: true,
            version,
            available_source_types,
            reason: None,
        }
    };

    tokio::time::timeout(PORTAL_PROBE_TIMEOUT, probe_fut)
        .await
        .unwrap_or_else(|_| PortalProbe {
            available: false,
            version: None,
            available_source_types: None,
            reason: Some(format!(
                "timed out probing session D-Bus / ScreenCast portal after {}s",
                PORTAL_PROBE_TIMEOUT.as_secs()
            )),
        })
}

/// Computes the deterministic XDG Desktop Portal `Request` object path for `handle_token`.
pub fn request_object_path(
    conn: &zbus::Connection,
    handle_token: &str,
) -> Result<zbus::zvariant::OwnedObjectPath, CaptureError> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| CaptureError::Unavailable("session D-Bus connection has no unique name".to_owned()))?;
    let sender = unique.as_str().trim_start_matches(':').replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}");
    zbus::zvariant::OwnedObjectPath::try_from(path)
        .map_err(|err| CaptureError::InvalidInput(format!("invalid portal request path: {err}")))
}

/// `SPA_CHUNK_FLAG_CORRUPTED` (`1 << 0`): buffer chunk data is corrupted.
pub const SPA_CHUNK_FLAG_CORRUPTED: u32 = 1 << 0;
/// `SPA_CHUNK_FLAG_EMPTY` (`1 << 1`): buffer chunk data is empty.
pub const SPA_CHUNK_FLAG_EMPTY: u32 = 1 << 1;

/// Pixel layout for raw PipeWire SPA video buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaVideoPixelFormat {
    /// 32-bit BGRA (preserves alpha channel).
    Bgra,
    /// 32-bit BGRx (opaque alpha = 255).
    Bgrx,
    /// 32-bit RGBA (preserves alpha channel).
    Rgba,
    /// 32-bit RGBx (opaque alpha = 255).
    Rgbx,
}

/// Extracts straight RGBA8 pixels from a PipeWire SPA buffer slice following SPA ring-buffer
/// semantics (`offset % maxsize`, `size.min(maxsize)`, contiguous and wrap-around reads) while
/// skipping corrupted (`SPA_CHUNK_FLAG_CORRUPTED`) and empty (`SPA_CHUNK_FLAG_EMPTY`) chunks.
///
/// Handles zero stride (tightly packed top-down), positive stride (`>= width * 4`), and negative
/// stride (`abs >= width * 4`, bottom-up row layout flipped to top-down RGBA8). Rejects invalid
/// non-zero strides whose magnitude is smaller than one pixel row (`width * 4`).
#[allow(clippy::too_many_arguments)]
pub fn extract_spa_video_frame_rgba(
    mapping: &[u8],
    chunk_flags: u32,
    chunk_offset: u32,
    chunk_size: u32,
    chunk_stride: i32,
    width: u32,
    height: u32,
    format: SpaVideoPixelFormat,
) -> Option<Vec<u8>> {
    if (chunk_flags & (SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY)) != 0 {
        return None;
    }
    let maxsize = mapping.len();
    if maxsize == 0 || width == 0 || height == 0 {
        return None;
    }

    let offset = (chunk_offset as usize) % maxsize;
    let size = (chunk_size as usize).min(maxsize);

    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let row_bytes = width_usize.checked_mul(4)?;
    let total_rgba_bytes = row_bytes.checked_mul(height_usize)?;
    let (row_stride, is_bottom_up) = match chunk_stride.cmp(&0) {
        std::cmp::Ordering::Equal => (row_bytes, false),
        std::cmp::Ordering::Greater => {
            let stride = usize::try_from(chunk_stride).ok()?;
            if stride < row_bytes {
                return None;
            }
            (stride, false)
        },
        std::cmp::Ordering::Less => {
            let stride = usize::try_from(chunk_stride.unsigned_abs()).ok()?;
            if stride < row_bytes {
                return None;
            }
            (stride, true)
        },
    };
    let required_bytes = height_usize
        .checked_sub(1)?
        .checked_mul(row_stride)?
        .checked_add(row_bytes)?;
    if size < required_bytes {
        return None;
    }

    let contiguous: Cow<'_, [u8]> = if let Some(end) = offset.checked_add(size)
        && end <= maxsize
    {
        Cow::Borrowed(&mapping[offset..end])
    } else {
        let first_len = maxsize - offset;
        let second_len = size - first_len;
        let mut buf = Vec::with_capacity(size);
        buf.extend_from_slice(&mapping[offset..maxsize]);
        buf.extend_from_slice(&mapping[..second_len]);
        Cow::Owned(buf)
    };

    let mut rgba = Vec::with_capacity(total_rgba_bytes);
    let is_rgba_order = matches!(format, SpaVideoPixelFormat::Rgba | SpaVideoPixelFormat::Rgbx);
    let opaque_alpha = matches!(format, SpaVideoPixelFormat::Bgrx | SpaVideoPixelFormat::Rgbx);

    for row in 0..height_usize {
        let src_row = if is_bottom_up { height_usize - 1 - row } else { row };
        let row_start = src_row.checked_mul(row_stride)?;
        let row_end = row_start.checked_add(row_bytes)?;
        let row_slice = contiguous.get(row_start..row_end)?;
        for px in row_slice.as_chunks::<4>().0 {
            let a = if opaque_alpha { 255 } else { px[3] };
            if is_rgba_order {
                rgba.extend_from_slice(&[px[0], px[1], px[2], a]);
            } else {
                rgba.extend_from_slice(&[px[2], px[1], px[0], a]);
            }
        }
    }

    Some(rgba)
}

/// Calls `CreateSession` on `org.freedesktop.portal.ScreenCast` and returns the request object path.
pub async fn create_screencast_session(
    conn: &zbus::Connection,
    handle_token: &str,
    session_handle_token: &str,
) -> Result<zbus::zvariant::OwnedObjectPath, CaptureError> {
    tokio::time::timeout(PORTAL_CALL_TIMEOUT, async {
        let proxy = zbus::Proxy::new(conn, PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, SCREENCAST_INTERFACE)
            .await
            .map_err(|err| CaptureError::Unavailable(format!("ScreenCast proxy error: {err}")))?;

        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(handle_token));
        options.insert("session_handle_token", Value::from(session_handle_token));

        proxy
            .call("CreateSession", &(options,))
            .await
            .map_err(|err| CaptureError::Unavailable(format!("CreateSession failed: {err}")))
    })
    .await
    .map_err(|_| CaptureError::Io {
        message: "portal CreateSession timed out".to_owned(),
        code: codes::TIMED_OUT,
    })?
}
