//! Windows screen capture implementation of [`ScreenCaptureBackend`].

use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nsh_core::JsonValue;
use nsh_platform_windows::windows::Win32::Foundation::POINT;
use nsh_platform_windows::windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use nsh_platform_windows::windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR, ID2D1DeviceContext,
};
use nsh_platform_windows::windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use nsh_platform_windows::windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HDC, MONITOR_DEFAULTTOPRIMARY,
    MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject,
};
use nsh_platform_windows::windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use nsh_platform_windows::windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, GetSystemMetrics, HICON,
    ICONINFO, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use nsh_platform_windows::{ComponentContext, ComponentFactory, Components, NativeComponent};
use nsh_screen_capture::{
    CaptureError, CapturePermissionStatus, CaptureSource, CaptureSourceKind, PREVIEW_COMPONENT_NAME,
    RawRgbaFrame, ScreenCaptureBackend, decode_frame_prop, downscale_rgba_to_max_dimension, set_backend,
};

/// Windows screen capture backend supporting `Windows.Graphics.Capture` / GDI virtual desktop readback.
#[derive(Debug, Default)]
pub struct WindowsGraphicsCaptureBackend;

impl ScreenCaptureBackend for WindowsGraphicsCaptureBackend {
    fn available(&self) -> bool {
        true
    }

    fn permission_status(&self) -> CapturePermissionStatus {
        CapturePermissionStatus::Granted
    }

    fn list_sources(&self) -> Result<Vec<CaptureSource>, CaptureError> {
        let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1) as u32;
        let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1) as u32;
        Ok(vec![CaptureSource {
            id: "display:virtual".to_owned(),
            kind: CaptureSourceKind::Display,
            title: "Virtual Screen".to_owned(),
            width,
            height,
            scale_factor: primary_display_scale_factor(),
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
                "window capture is not yet supported by the Windows GDI backend".to_owned(),
            ));
        }

        match source_id {
            None | Some("display:virtual") => {},
            Some(id) if id.starts_with("window:") => {
                return Err(CaptureError::Unavailable(format!(
                    "window capture for `{id}` is not yet supported by the Windows GDI backend"
                )));
            },
            Some(other) => {
                return Err(CaptureError::InvalidInput(format!(
                    "unknown Windows capture sourceId `{other}`"
                )));
            },
        }

        capture_virtual_screen_gdi(include_cursor)
    }
}

fn primary_display_scale_factor() -> f64 {
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    if !monitor.is_invalid() {
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x > 0
        {
            return f64::from(dpi_x) / 96.0;
        }
    }
    let system_dpi = unsafe { GetDpiForSystem() };
    if system_dpi > 0 {
        return f64::from(system_dpi) / 96.0;
    }
    1.0
}

fn draw_visible_cursor(hdc_mem: HDC, origin_x: i32, origin_y: i32) {
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetCursorInfo(&mut ci) }.is_err() {
        return;
    }
    if (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.is_invalid() {
        return;
    }

    let hicon = HICON(ci.hCursor.0);
    let mut icon_info = ICONINFO::default();
    let (hot_x, hot_y) = if unsafe { GetIconInfo(hicon, &mut icon_info) }.is_ok() {
        let hx = icon_info.xHotspot as i32;
        let hy = icon_info.yHotspot as i32;
        if !icon_info.hbmMask.is_invalid() {
            unsafe {
                let _ = DeleteObject(icon_info.hbmMask.into());
            }
        }
        if !icon_info.hbmColor.is_invalid() {
            unsafe {
                let _ = DeleteObject(icon_info.hbmColor.into());
            }
        }
        (hx, hy)
    } else {
        (0, 0)
    };

    let draw_x = ci.ptScreenPos.x - origin_x - hot_x;
    let draw_y = ci.ptScreenPos.y - origin_y - hot_y;
    let _ = unsafe { DrawIconEx(hdc_mem, draw_x, draw_y, hicon, 0, 0, 0, None, DI_NORMAL) };
}

fn capture_virtual_screen_gdi(include_cursor: bool) -> Result<RawRgbaFrame, CaptureError> {
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);

    let hdc_screen = unsafe { GetDC(None) };
    if hdc_screen.is_invalid() {
        return Err(CaptureError::Unavailable(
            "GetDC(NULL) failed to acquire desktop device context".to_owned(),
        ));
    }

    let hdc_mem = unsafe { CreateCompatibleDC(Some(hdc_screen)) };
    let hbitmap = unsafe { CreateCompatibleBitmap(hdc_screen, width, height) };
    if hdc_mem.is_invalid() || hbitmap.is_invalid() {
        if !hbitmap.is_invalid() {
            unsafe {
                let _ = DeleteObject(hbitmap.into());
            }
        }
        if !hdc_mem.is_invalid() {
            unsafe {
                let _ = DeleteDC(hdc_mem);
            }
        }
        unsafe {
            ReleaseDC(None, hdc_screen);
        }
        return Err(CaptureError::Unavailable("failed to allocate GDI capture bitmap".to_owned()));
    }

    let old_obj = unsafe { SelectObject(hdc_mem, hbitmap.into()) };
    if old_obj.is_invalid() {
        unsafe {
            let _ = DeleteObject(hbitmap.into());
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
        }
        return Err(CaptureError::Unavailable(
            "SelectObject failed to select capture bitmap into memory DC".to_owned(),
        ));
    }

    let blt_ok =
        unsafe { BitBlt(hdc_mem, 0, 0, width, height, Some(hdc_screen), x, y, SRCCOPY | CAPTUREBLT) };

    if blt_ok.is_ok() && include_cursor {
        draw_visible_cursor(hdc_mem, x, y);
    }

    // Win32 GetDIBits requires the bitmap not to be selected into any DC.
    let restored = unsafe { SelectObject(hdc_mem, old_obj) };

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
    let lines = if blt_ok.is_ok() && !restored.is_invalid() {
        unsafe {
            GetDIBits(
                hdc_mem,
                hbitmap,
                0,
                height as u32,
                Some(bgra.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        }
    } else {
        0
    };

    unsafe {
        let _ = DeleteObject(hbitmap.into());
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);
    }

    if lines != height {
        return Err(CaptureError::Unavailable(format!(
            "GetDIBits copied {lines} of {height} scan lines"
        )));
    }

    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        px[3] = 255;
    }

    Ok(RawRgbaFrame {
        width: width as u32,
        height: height as u32,
        pixels: bgra,
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0),
    })
}

/// Installs [`WindowsGraphicsCaptureBackend`] as the process-wide screen capture backend.
pub fn install_backend() {
    set_backend(Some(Arc::new(WindowsGraphicsCaptureBackend)));
}

/// Registers the `nsh-screen-capture.preview` native component and installs the Windows backend.
pub fn register(components: &Components) {
    install_backend();
    let factory: ComponentFactory = Rc::new(|context: ComponentContext| -> Box<dyn NativeComponent> {
        Box::new(WindowsPreviewComponent { context, frame: None })
    });
    components.register(PREVIEW_COMPONENT_NAME, factory);
}

struct DecodedPreviewFrame {
    width: u32,
    height: u32,
    premultiplied_bgra: Vec<u8>,
}

fn rgba_to_premultiplied_bgra(mut pixels: Vec<u8>) -> Vec<u8> {
    let mul = |c: u8, a: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
    for px in pixels.as_chunks_mut::<4>().0 {
        let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
        px[0] = mul(b, a);
        px[1] = mul(g, a);
        px[2] = mul(r, a);
    }
    pixels
}

fn aspect_fit_rect(src_w: f32, src_h: f32, dst_w: f32, dst_h: f32) -> D2D_RECT_F {
    let scale = (dst_w / src_w).min(dst_h / src_h);
    let draw_w = src_w * scale;
    let draw_h = src_h * scale;
    let left = (dst_w - draw_w) * 0.5;
    let top = (dst_h - draw_h) * 0.5;
    D2D_RECT_F {
        left,
        top,
        right: left + draw_w,
        bottom: top + draw_h,
    }
}

struct WindowsPreviewComponent {
    context: ComponentContext,
    frame: Option<DecodedPreviewFrame>,
}

impl NativeComponent for WindowsPreviewComponent {
    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        let Some(frame) = &self.frame else {
            return;
        };
        if size.0 <= 0.0 || size.1 <= 0.0 {
            return;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let max_dim = unsafe { dc.GetMaximumBitmapSize() }.max(1);
        let scaled;
        let (bmp_w, bmp_h, bmp_pixels) = if frame.width > max_dim || frame.height > max_dim {
            let Ok((sw, sh, sp)) = downscale_rgba_to_max_dimension(
                frame.width,
                frame.height,
                &frame.premultiplied_bgra,
                max_dim,
            ) else {
                return;
            };
            scaled = sp;
            (sw, sh, scaled.as_slice())
        } else {
            (frame.width, frame.height, frame.premultiplied_bgra.as_slice())
        };
        let bitmap_size = D2D_SIZE_U {
            width: bmp_w,
            height: bmp_h,
        };
        let Ok(bitmap) =
            (unsafe { dc.CreateBitmap(bitmap_size, Some(bmp_pixels.as_ptr().cast()), bmp_w * 4, &props) })
        else {
            return;
        };
        let dest = aspect_fit_rect(frame.width as f32, frame.height as f32, size.0, size.1);
        unsafe {
            dc.DrawBitmap(&bitmap, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
        }
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name != "frame" {
            return;
        }
        let Some(val) = value.filter(|v| !v.is_null()) else {
            self.frame = None;
            self.context.redraw();
            return;
        };
        match decode_frame_prop(val) {
            Ok((width, height, pixels)) => {
                self.frame = Some(DecodedPreviewFrame {
                    width,
                    height,
                    premultiplied_bgra: rgba_to_premultiplied_bgra(pixels),
                });
            },
            Err(_) => {
                self.frame = None;
            },
        }
        self.context.redraw();
    }
}
