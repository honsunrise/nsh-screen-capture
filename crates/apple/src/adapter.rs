//! macOS ScreenCaptureKit implementation of [`ScreenCaptureBackend`].

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nsh_core::JsonValue;
use nsh_platform_macos::{AppView, ComponentContext, ComponentFactory, Components, NativeComponent};
use nsh_screen_capture::{
    CaptureError, CaptureFormat, CapturePermissionStatus, CaptureSource, CaptureSourceKind,
    PREVIEW_COMPONENT_NAME, RawRgbaFrame, ScreenCaptureBackend, decode_frame_prop, encode_frame, set_backend,
};
use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{NSImage, NSImageScaling, NSImageView, NSView};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGDataProvider, CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGImage,
    CGMainDisplayID, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess,
};
use objc2_foundation::NSData;

static SCREEN_CAPTURE_DENIED: AtomicBool = AtomicBool::new(false);

/// macOS screen capture backend backed by CoreGraphics / ScreenCaptureKit permissions.
#[derive(Debug, Default)]
pub struct AppleScreenCaptureKitBackend;

impl ScreenCaptureBackend for AppleScreenCaptureKitBackend {
    fn available(&self) -> bool {
        true
    }

    fn permission_status(&self) -> CapturePermissionStatus {
        if CGPreflightScreenCaptureAccess() {
            SCREEN_CAPTURE_DENIED.store(false, Ordering::SeqCst);
            CapturePermissionStatus::Granted
        } else if SCREEN_CAPTURE_DENIED.load(Ordering::SeqCst) {
            CapturePermissionStatus::Denied
        } else {
            CapturePermissionStatus::NotDetermined
        }
    }

    fn list_sources(&self) -> Result<Vec<CaptureSource>, CaptureError> {
        let main_id = CGMainDisplayID();
        let bounds = CGDisplayBounds(main_id);
        let logical_width = bounds.size.width.max(1.0);
        let logical_height = bounds.size.height.max(1.0);
        let (width, height, scale_factor) = match CGDisplayCopyDisplayMode(main_id) {
            Some(mode) => {
                let px_w = CGDisplayMode::pixel_width(Some(&mode));
                let px_h = CGDisplayMode::pixel_height(Some(&mode));
                if px_w > 0 && px_h > 0 {
                    let scale = (px_w as f64) / logical_width;
                    let scale_factor = if scale.is_finite() && scale > 0.0 {
                        scale
                    } else {
                        1.0
                    };
                    (px_w as u32, px_h as u32, scale_factor)
                } else {
                    (logical_width as u32, logical_height as u32, 1.0)
                }
            },
            None => (logical_width as u32, logical_height as u32, 1.0),
        };
        Ok(vec![CaptureSource {
            id: format!("display:{main_id}"),
            kind: CaptureSourceKind::Display,
            title: "Main Display".to_owned(),
            width,
            height,
            scale_factor,
            is_primary: true,
        }])
    }

    fn capture_raw(
        &self,
        source_id: Option<&str>,
        kind: Option<CaptureSourceKind>,
        include_cursor: bool,
    ) -> Result<RawRgbaFrame, CaptureError> {
        if matches!(kind, Some(CaptureSourceKind::Window)) {
            return Err(CaptureError::Unavailable(
                "window capture is not yet supported by the macOS CoreGraphics backend".to_owned(),
            ));
        }

        let display_id: CGDirectDisplayID = match source_id {
            None => CGMainDisplayID(),
            Some(id) if id.starts_with("window:") => {
                return Err(CaptureError::Unavailable(format!(
                    "window capture for `{id}` is not yet supported by the macOS CoreGraphics backend"
                )));
            },
            Some(id) => {
                let Some(raw) = id.strip_prefix("display:") else {
                    return Err(CaptureError::InvalidInput(format!("unknown macOS capture sourceId `{id}`")));
                };
                let parsed = raw.parse::<u32>().map_err(|_| {
                    CaptureError::InvalidInput(format!("invalid macOS display sourceId `{id}`"))
                })?;
                if CGDisplayCopyDisplayMode(parsed).is_none() {
                    return Err(CaptureError::InvalidInput(format!("unknown macOS display `{id}`")));
                }
                parsed
            },
        };

        if include_cursor {
            return Err(CaptureError::Unavailable(
                "includeCursor is not supported by the macOS CoreGraphics display capture backend".to_owned(),
            ));
        }

        if !CGPreflightScreenCaptureAccess() {
            if !CGRequestScreenCaptureAccess() {
                SCREEN_CAPTURE_DENIED.store(true, Ordering::SeqCst);
                return Err(CaptureError::AccessDenied {
                    message: "macOS screen recording permission was denied".to_owned(),
                    permission: "screenCapture",
                    resource: source_id.unwrap_or("display").to_owned(),
                });
            }
            SCREEN_CAPTURE_DENIED.store(false, Ordering::SeqCst);
        } else {
            SCREEN_CAPTURE_DENIED.store(false, Ordering::SeqCst);
        }

        let image = capture_display_image(display_id)
            .ok_or_else(|| CaptureError::Unavailable(format!("failed to capture display {display_id}")))?;

        cgimage_to_rgba(&image)
    }
}

#[allow(deprecated)]
fn capture_display_image(display_id: CGDirectDisplayID) -> Option<CFRetained<CGImage>> {
    use objc2_core_graphics::CGDisplayCreateImage;
    CGDisplayCreateImage(display_id)
}

fn cgimage_to_rgba(image: &CGImage) -> Result<RawRgbaFrame, CaptureError> {
    let width = CGImage::width(Some(image)) as u32;
    let height = CGImage::height(Some(image)) as u32;
    if width == 0 || height == 0 {
        return Err(CaptureError::InvalidInput("captured CGImage has zero dimensions".to_owned()));
    }
    let data_provider = CGImage::data_provider(Some(image))
        .ok_or_else(|| CaptureError::Encode("CGImage missing data provider".to_owned()))?;
    let cf_data = CGDataProvider::data(Some(&data_provider))
        .ok_or_else(|| CaptureError::Encode("CGDataProvider returned empty data".to_owned()))?;
    let bytes = cf_data.to_vec();
    let row_bytes = (width as usize) * 4;
    let bytes_per_row = CGImage::bytes_per_row(Some(image)).max(row_bytes);
    let required_bytes = bytes_per_row * (height as usize - 1) + row_bytes;
    if bytes.len() < required_bytes {
        return Err(CaptureError::Encode(
            "CGImage pixel buffer smaller than expected stride-adjusted size".to_owned(),
        ));
    }

    // Convert BGRA (CoreGraphics little-endian 32bpp) row-by-row to straight RGBA8.
    let mut rgba = Vec::with_capacity(row_bytes * (height as usize));
    for row in 0..height as usize {
        let start = row * bytes_per_row;
        let row_slice = &bytes[start..start + row_bytes];
        for px in row_slice.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }

    Ok(RawRgbaFrame {
        width,
        height,
        pixels: rgba,
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0),
    })
}

/// Installs [`AppleScreenCaptureKitBackend`] as the process-wide screen capture backend.
pub fn install_backend() {
    set_backend(Some(Arc::new(AppleScreenCaptureKitBackend)));
}

/// Registers the preview component and installs the macOS backend on an [`AppView`].
pub fn register(app: &AppView) {
    install_backend();
    app.register_component(PREVIEW_COMPONENT_NAME, factory());
}

/// Registers the preview component and installs the macOS backend on [`Components`].
pub fn register_components(components: &Components) {
    install_backend();
    components.register(PREVIEW_COMPONENT_NAME, factory());
}

fn factory() -> ComponentFactory {
    Rc::new(|context: ComponentContext| -> Box<dyn NativeComponent> {
        Box::new(ApplePreviewComponent::new(context))
    })
}

struct ApplePreviewComponent {
    _context: ComponentContext,
    image_view: Retained<NSImageView>,
}

impl ApplePreviewComponent {
    fn new(context: ComponentContext) -> Self {
        let mtm = unsafe { MainThreadMarker::new_unchecked() };
        let image_view = NSImageView::new(mtm);
        image_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        Self {
            _context: context,
            image_view,
        }
    }
}

impl NativeComponent for ApplePreviewComponent {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(Retained::into_super(self.image_view.clone()))
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name != "frame" {
            return;
        }
        let Some(val) = value.filter(|v| !v.is_null()) else {
            self.image_view.setImage(None);
            return;
        };
        let Ok((width, height, pixels)) = decode_frame_prop(val) else {
            self.image_view.setImage(None);
            return;
        };
        let raw = RawRgbaFrame {
            width,
            height,
            pixels,
            timestamp_ms: 0.0,
        };
        let Ok(png) = encode_frame(&raw, CaptureFormat::Png) else {
            self.image_view.setImage(None);
            return;
        };
        let data = NSData::with_bytes(&png.bytes);
        let image = NSImage::initWithData(NSImage::alloc(), &data);
        self.image_view.setImage(image.as_deref());
    }
}
