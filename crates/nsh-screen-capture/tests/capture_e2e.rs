//! Real integration and E2E tests for `nsh-screen-capture` (zero mocks).

#[cfg(all(unix, not(target_os = "macos")))]
use std::ffi::OsString;
#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use nsh_core::JsonValue;
use nsh_core::access::{Access, Capabilities, TrustedPaths, canonicalize as access_canonicalize};
use nsh_core::element::{Quotas, System, codes, declarations};
use nsh_core::prelude::*;
use nsh_engine::EngineConfig;
#[cfg(target_os = "linux")]
use nsh_screen_capture::CapturePermissionStatus;
#[cfg(unix)]
use nsh_screen_capture::authorize_output_path;
use nsh_screen_capture::{
    CaptureError, CaptureFormat, CaptureOptions, CapturePreview, CapturePreviewProps, CaptureRegion,
    CaptureSource, CaptureSourceKind, MAX_FRAME_RGBA_BYTES, RawRgbaFrame, ScreenCapture,
    ScreenCaptureBackend, WINDOWS_PREVIEW_MAX_DIMENSION, backend, clamp_region, crop_rgba, decode_frame_prop,
    decode_preview_rgba, decode_to_rgba, downscale_rgba_to_max_dimension, encode_and_write_frame,
    encode_frame, is_capture_available, set_backend, validate_raw_frame, validate_region,
};
use nsh_testing::{Headless, windowed_root};

fn make_write_system_with_data_dir(write_roots: Vec<String>, data_dir: Option<PathBuf>) -> System {
    let mut caps = Capabilities::default();
    caps.fs.write = write_roots;
    System::new(
        Arc::new(Access {
            declared: caps,
            granted: None,
        }),
        data_dir,
        TrustedPaths::default(),
        Quotas::default(),
    )
}

fn make_write_system(write_roots: Vec<String>) -> System {
    make_write_system_with_data_dir(write_roots, None)
}

fn make_checkerboard_rgba(width: u32, height: u32) -> RawRgbaFrame {
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        for x in 0..width {
            let r = ((x * 255) / width.max(1)) as u8;
            let g = ((y * 255) / height.max(1)) as u8;
            let b = if (x + y).is_multiple_of(2) { 220 } else { 40 };
            pixels.extend_from_slice(&[r, g, b, 255]);
        }
    }
    RawRgbaFrame {
        width,
        height,
        pixels,
        timestamp_ms: 1_700_000_000_000.0,
    }
}

#[test]
fn rgba_crop_and_png_jpeg_encoding_roundtrip() {
    let frame = make_checkerboard_rgba(64, 48);

    // Strict bounds validation rejects zero and out-of-bounds regions.
    assert_eq!(
        validate_region(
            64,
            48,
            CaptureRegion {
                x: 0,
                y: 0,
                width: 0,
                height: 10
            }
        )
        .unwrap_err()
        .code(),
        "EINVAL"
    );
    assert_eq!(
        validate_region(
            64,
            48,
            CaptureRegion {
                x: 50,
                y: 10,
                width: 20,
                height: 10
            }
        )
        .unwrap_err()
        .code(),
        "EINVAL"
    );

    // Clamping clamps partially overlapping regions cleanly and rejects disjoint origins.
    let clamped = clamp_region(
        64,
        48,
        CaptureRegion {
            x: 50,
            y: 40,
            width: 30,
            height: 20,
        },
    )
    .expect("clamp partial overlap");
    assert_eq!(
        clamped,
        CaptureRegion {
            x: 50,
            y: 40,
            width: 14,
            height: 8
        }
    );
    assert_eq!(
        clamp_region(
            64,
            48,
            CaptureRegion {
                x: 64,
                y: 0,
                width: 10,
                height: 10
            }
        )
        .unwrap_err()
        .code(),
        "EINVAL"
    );

    // Crop + encode PNG + decode back to exact straight RGBA pixels.
    let cropped = crop_rgba(
        &frame,
        CaptureRegion {
            x: 8,
            y: 6,
            width: 24,
            height: 16,
        },
    )
    .expect("crop_rgba");
    assert_eq!((cropped.width, cropped.height), (24, 16));

    let png_frame = encode_frame(&cropped, CaptureFormat::Png).expect("encode png");
    assert!(png_frame.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let (dw, dh, decoded_rgba) = decode_to_rgba(&png_frame).expect("decode png");
    assert_eq!((dw, dh), (24, 16));
    assert_eq!(decoded_rgba, cropped.pixels);

    // Encode JPEG + decode back.
    let jpeg_frame = encode_frame(&cropped, CaptureFormat::Jpeg).expect("encode jpeg");
    assert!(jpeg_frame.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    let (jw, jh, jpeg_rgba) = decode_to_rgba(&jpeg_frame).expect("decode jpeg");
    assert_eq!((jw, jh), (24, 16));
    assert_eq!(jpeg_rgba.len(), 24 * 16 * 4);

    // Raw RGBA passthrough.
    let raw_frame = encode_frame(&cropped, CaptureFormat::Rgba).expect("encode rgba");
    assert_eq!(raw_frame.bytes, cropped.pixels);
}

#[cfg(target_os = "linux")]
#[test]
fn real_linux_portal_probe_reports_status_without_panicking() {
    let probe = nsh_screen_capture::portal::probe_screencast_portal();
    assert!(!ScreenCapture::available());

    let sys = make_write_system(Vec::new());
    let status = ScreenCapture::permission_status(sys).expect("permission_status");
    if probe.available {
        assert_eq!(status, CapturePermissionStatus::NotDetermined);
    } else {
        assert_eq!(status, CapturePermissionStatus::Unavailable);
        assert!(probe.reason.is_some());
    }
}

#[test]
fn fs_write_capability_and_symlink_escape_enforced_on_real_disk() {
    let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
    let outside_dir = tempfile::tempdir().expect("outside tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let outside_root = access_canonicalize(outside_dir.path()).expect("canon outside");

    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_checkerboard_rgba(32, 24);

    // Allowed write succeeds and produces a real readable PNG file on disk.
    let ok_path = allowed_root.join("shot.png");
    let written = encode_and_write_frame(
        &raw,
        Some(CaptureRegion {
            x: 4,
            y: 4,
            width: 16,
            height: 12,
        }),
        CaptureFormat::Png,
        &ok_path.to_string_lossy(),
        &sys,
    )
    .expect("authorized capture write");
    assert_eq!((written.width, written.height), (16, 12));
    assert!(PathBuf::from(&written.path).is_file());
    let disk_bytes = std::fs::read(&written.path).expect("read written png");
    assert_eq!(disk_bytes.len() as u64, written.bytes_written);
    assert!(disk_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Ungranted write path fails with ERR_ACCESS_DENIED.
    let ungranted_path = outside_root.join("forbidden.png");
    let err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &ungranted_path.to_string_lossy(), &sys)
        .expect_err("ungranted write must fail");
    assert_eq!(err.code(), codes::ACCESS_DENIED);

    // `ScreenCapture::capture_to_file` also rejects ungranted paths immediately with ERR_ACCESS_DENIED.
    let api_err = ScreenCapture::capture_to_file(
        ungranted_path.to_string_lossy().into_owned(),
        Some(CaptureOptions::default()),
        sys.clone(),
    )
    .expect_err("capture_to_file must enforce capabilities.fs.write");
    assert_eq!(api_err.code(), Some(codes::ACCESS_DENIED));

    // Symlink escape inside allowed root pointing outside is rejected.
    #[cfg(unix)]
    {
        let escape_dir = allowed_root.join("escape_link");
        std::os::unix::fs::symlink(&outside_root, &escape_dir).expect("create symlink");
        let escape_file = escape_dir.join("leak.png");
        let sym_err = authorize_output_path(&escape_file.to_string_lossy(), &sys)
            .expect_err("symlink escape must be denied");
        assert_eq!(sym_err.code(), codes::ACCESS_DENIED);
    }
}

#[test]
fn typescript_declarations_include_capture_api_and_preview() {
    let reg = nsh_screen_capture::registry();
    assert_eq!(reg.specifier(), Some("nsh-screen-capture"));
    let dts = declarations(&reg, &[]);
    assert!(dts.contains("ScreenCapture"), "{dts}");
    assert!(dts.contains("captureOnce"), "{dts}");
    assert!(dts.contains("captureToFile"), "{dts}");
    assert!(dts.contains("CapturePreview"), "{dts}");
    assert!(dts.contains("CaptureFrame"), "{dts}");
    assert!(dts.contains("CaptureSource"), "{dts}");
    assert!(dts.contains("CaptureRegion"), "{dts}");
}

#[component]
fn PreviewProbe() -> impl IntoElement {
    let raw = make_checkerboard_rgba(32, 24);
    let png = encode_frame(&raw, CaptureFormat::Png).expect("encode preview png");
    let frame = signal(Some(png));
    let label = signal("Preview mounted: 32x24".to_owned());

    view()
        .child(text(move || label.get()))
        .child(CapturePreview::element(CapturePreviewProps {
            frame: frame.into(),
            width: Some(160).into(),
            height: Some(120).into(),
        }))
}

#[test]
fn headless_capture_preview_renders_real_encoded_buffer() {
    let mut app = Headless::start(EngineConfig::new(windowed_root::<PreviewProbe>()))
        .expect("start headless preview app");
    app.wait_for("Preview mounted: 32x24")
        .expect("CapturePreview mounted cleanly in headless screen");
}

#[test]
fn decode_to_rgba_rejects_mismatched_metadata_dimensions() {
    let raw = make_checkerboard_rgba(32, 24);
    let mut png = encode_frame(&raw, CaptureFormat::Png).expect("encode png");
    png.width = 999;
    png.height = 999;

    let err = decode_to_rgba(&png).expect_err("mismatched PNG metadata dimensions must fail");
    assert_eq!(err.code(), "EINVAL");

    let mut jpeg = encode_frame(&raw, CaptureFormat::Jpeg).expect("encode jpeg");
    jpeg.width = 16;
    let err_jpeg = decode_to_rgba(&jpeg).expect_err("mismatched JPEG metadata width must fail");
    assert_eq!(err_jpeg.code(), "EINVAL");
}

#[test]
fn decode_to_rgba_rejects_format_label_mismatch() {
    let raw = make_checkerboard_rgba(32, 24);
    let png = encode_frame(&raw, CaptureFormat::Png).expect("encode png");
    let jpeg = encode_frame(&raw, CaptureFormat::Jpeg).expect("encode jpeg");

    // Unmodified frames decode cleanly.
    let (pw, ph, png_pixels) = decode_to_rgba(&png).expect("valid png decode");
    assert_eq!((pw, ph), (32, 24));
    assert_eq!(png_pixels, raw.pixels);
    let (jw, jh, _) = decode_to_rgba(&jpeg).expect("valid jpeg decode");
    assert_eq!((jw, jh), (32, 24));

    // Swapping PNG and JPEG format labels must fail with EINVAL.
    let mut png_labeled_jpeg = png.clone();
    png_labeled_jpeg.format = CaptureFormat::Jpeg;
    assert_eq!(
        decode_to_rgba(&png_labeled_jpeg)
            .expect_err("PNG bytes labeled as JPEG must fail")
            .code(),
        "EINVAL"
    );

    let mut jpeg_labeled_png = jpeg.clone();
    jpeg_labeled_png.format = CaptureFormat::Png;
    assert_eq!(
        decode_to_rgba(&jpeg_labeled_png)
            .expect_err("JPEG bytes labeled as PNG must fail")
            .code(),
        "EINVAL"
    );

    // Corrupt unrecognized bytes continue returning EIO decode failure.
    let mut corrupt = png;
    corrupt.bytes = b"not-a-valid-image".to_vec();
    assert_eq!(
        decode_to_rgba(&corrupt)
            .expect_err("corrupt image bytes must fail")
            .code(),
        "EIO"
    );
}

#[test]
fn encode_and_decode_enforce_consistent_frame_size_limit() {
    // 16384 x 9000 x 4 = 589,824,000 bytes > MAX_FRAME_RGBA_BYTES (256 MiB):
    // both encode and decode must consistently reject with EINVAL.
    const {
        assert!(16_384usize * 9_000 * 4 > MAX_FRAME_RGBA_BYTES);
    }
    let oversized_raw = RawRgbaFrame {
        width: 16_384,
        height: 9_000,
        pixels: Vec::new(),
        timestamp_ms: 0.0,
    };
    assert_eq!(
        validate_raw_frame(&oversized_raw)
            .expect_err("oversized raw frame must be rejected")
            .code(),
        "EINVAL"
    );
    assert_eq!(
        encode_frame(&oversized_raw, CaptureFormat::Png)
            .expect_err("oversized encode_frame must be rejected")
            .code(),
        "EINVAL"
    );
    let oversized_png = nsh_screen_capture::CaptureFrame {
        width: 16_384,
        height: 9_000,
        format: CaptureFormat::Png,
        bytes: Vec::new(),
        timestamp_ms: 0.0,
    };
    assert_eq!(
        decode_to_rgba(&oversized_png)
            .expect_err("oversized PNG decode must be rejected")
            .code(),
        "EINVAL"
    );
    let oversized_rgba = nsh_screen_capture::CaptureFrame {
        width: 16_384,
        height: 9_000,
        format: CaptureFormat::Rgba,
        bytes: Vec::new(),
        timestamp_ms: 0.0,
    };
    assert_eq!(
        decode_to_rgba(&oversized_rgba)
            .expect_err("oversized RGBA decode must be rejected")
            .code(),
        "EINVAL"
    );

    // Valid large frame within MAX_FRAME_RGBA_BYTES roundtrips through encode and decode cleanly.
    let large_valid = make_solid_rgba(2048, 1024, [40, 120, 210, 255]);
    let encoded = encode_frame(&large_valid, CaptureFormat::Png).expect("encode 2048x1024 png");
    let (w, h, decoded) = decode_to_rgba(&encoded).expect("decode 2048x1024 png");
    assert_eq!((w, h), (2048, 1024));
    assert_eq!(decoded, large_valid.pixels);
}

#[test]
fn decode_to_rgba_supports_16bit_rgba16_png_within_output_limit() {
    // 5120 x 4096 RGBA16 needs 160 MiB intermediate buffer but only 80 MiB RGBA8 output (<= 256 MiB).
    let (width, height) = (5120u32, 4096u32);
    let pixel_count = (width as usize) * (height as usize);
    let mut raw16 = vec![0u8; pixel_count * 8];
    // Big-endian RGBA16 pixel: R=0xFFFF, G=0x0000, B=0x8080, A=0xFFFF -> RGBA8 [255, 0, 128, 255].
    for px in raw16.as_chunks_mut::<8>().0 {
        *px = [0xFF, 0xFF, 0x00, 0x00, 0x80, 0x80, 0xFF, 0xFF];
    }

    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new_with_quality(
        &mut png_bytes,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::NoFilter,
    );
    encoder
        .write_image(&raw16, width, height, ExtendedColorType::Rgba16)
        .expect("encode 5120x4096 RGBA16 png");

    let frame = nsh_screen_capture::CaptureFrame {
        width,
        height,
        format: CaptureFormat::Png,
        bytes: png_bytes.clone(),
        timestamp_ms: 0.0,
    };
    let (dw, dh, decoded) = decode_to_rgba(&frame).expect("decode 16-bit RGBA16 png");
    assert_eq!((dw, dh), (width, height));
    assert_eq!(decoded.len(), pixel_count * 4);
    assert_eq!(&decoded[0..4], &[255, 0, 128, 255]);
    assert_eq!(&decoded[decoded.len() - 4..], &[255, 0, 128, 255]);

    // Also verify Base64 `decode_frame_prop` decodes the same 16-bit PNG cleanly.
    let prop: JsonValue = [
        ("width".to_owned(), JsonValue::from(width)),
        ("height".to_owned(), JsonValue::from(height)),
        ("format".to_owned(), JsonValue::from("png")),
        ("bytes".to_owned(), JsonValue::from(encode_base64_std(&png_bytes))),
    ]
    .into_iter()
    .collect();
    let (pw, ph, prop_decoded) = decode_frame_prop(&prop).expect("decode 16-bit PNG via base64 prop");
    assert_eq!((pw, ph), (width, height));
    assert_eq!(prop_decoded.len(), pixel_count * 4);
    assert_eq!(&prop_decoded[0..4], &[255, 0, 128, 255]);
}

#[test]
fn downscale_rgba_to_max_dimension_clamps_wide_and_tall_frames() {
    let wide = make_solid_rgba(17_000, 128, [220, 10, 20, 255]);
    let (ww, wh, wpixels) = downscale_rgba_to_max_dimension(wide.width, wide.height, &wide.pixels, 16_384)
        .expect("downscale wide frame");
    assert_eq!((ww, wh), (16_384, 123));
    assert_eq!(wpixels.len(), (ww as usize) * (wh as usize) * 4);
    assert_eq!(&wpixels[0..4], &[220, 10, 20, 255]);
    assert_eq!(&wpixels[wpixels.len() - 4..], &[220, 10, 20, 255]);

    let tall = make_solid_rgba(128, 17_000, [10, 20, 220, 255]);
    let (tw, th, tpixels) = downscale_rgba_to_max_dimension(tall.width, tall.height, &tall.pixels, 16_384)
        .expect("downscale tall frame");
    assert_eq!((tw, th), (123, 16_384));
    assert_eq!(tpixels.len(), (tw as usize) * (th as usize) * 4);
    assert_eq!(&tpixels[0..4], &[10, 20, 220, 255]);

    let exact = make_solid_rgba(16_384, 4, [5, 200, 50, 255]);
    let (ew, eh, epixels) = downscale_rgba_to_max_dimension(exact.width, exact.height, &exact.pixels, 16_384)
        .expect("exact-bound frame stays unchanged");
    assert_eq!((ew, eh), (16_384, 4));
    assert_eq!(epixels, exact.pixels);

    assert_eq!(
        downscale_rgba_to_max_dimension(16, 16, &[0u8; 16 * 16 * 4], 0)
            .expect_err("zero max_dim must fail")
            .code(),
        "EINVAL"
    );
}

#[test]
fn decode_preview_rgba_downscales_oversized_two_color_frame_for_windows_limit() {
    // 17000 x 128 two-color frame: left half red, right half blue.
    let (w, h) = (17_000u32, 128u32);
    let mut wide_pixels = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for _y in 0..h {
        for x in 0..w {
            if x < w / 2 {
                wide_pixels.extend_from_slice(&[230, 10, 10, 255]);
            } else {
                wide_pixels.extend_from_slice(&[10, 10, 230, 255]);
            }
        }
    }
    let wide_png = encode_frame(
        &RawRgbaFrame {
            width: w,
            height: h,
            pixels: wide_pixels,
            timestamp_ms: 0.0,
        },
        CaptureFormat::Png,
    )
    .expect("encode 17000x128 png");

    let (dw, dh, dpixels) = decode_preview_rgba(&wide_png, Some(WINDOWS_PREVIEW_MAX_DIMENSION))
        .expect("downscale wide preview frame");
    assert_eq!((dw, dh), (WINDOWS_PREVIEW_MAX_DIMENSION, 62));
    assert_eq!(dpixels.len(), (dw as usize) * (dh as usize) * 4);
    let left_idx = ((dh as usize / 2) * (dw as usize) + (dw as usize / 4)) * 4;
    let right_idx = ((dh as usize / 2) * (dw as usize) + (dw as usize * 3 / 4)) * 4;
    assert_eq!(&dpixels[left_idx..left_idx + 4], &[230, 10, 10, 255]);
    assert_eq!(&dpixels[right_idx..right_idx + 4], &[10, 10, 230, 255]);

    // 128 x 17000 two-color frame: top half red, bottom half blue.
    let (tw, th) = (128u32, 17_000u32);
    let mut tall_pixels = Vec::with_capacity((tw as usize) * (th as usize) * 4);
    for y in 0..th {
        let color = if y < th / 2 {
            [230, 10, 10, 255]
        } else {
            [10, 10, 230, 255]
        };
        for _x in 0..tw {
            tall_pixels.extend_from_slice(&color);
        }
    }
    let tall_png = encode_frame(
        &RawRgbaFrame {
            width: tw,
            height: th,
            pixels: tall_pixels,
            timestamp_ms: 0.0,
        },
        CaptureFormat::Png,
    )
    .expect("encode 128x17000 png");

    let (tdw, tdh, tdpixels) = decode_preview_rgba(&tall_png, Some(WINDOWS_PREVIEW_MAX_DIMENSION))
        .expect("downscale tall preview frame");
    assert_eq!((tdw, tdh), (62, WINDOWS_PREVIEW_MAX_DIMENSION));
    let top_idx = ((tdh as usize / 4) * (tdw as usize) + (tdw as usize / 2)) * 4;
    let bot_idx = ((tdh as usize * 3 / 4) * (tdw as usize) + (tdw as usize / 2)) * 4;
    assert_eq!(&tdpixels[top_idx..top_idx + 4], &[230, 10, 10, 255]);
    assert_eq!(&tdpixels[bot_idx..bot_idx + 4], &[10, 10, 230, 255]);

    // Normal-sized frame stays untouched.
    let normal_raw = make_checkerboard_rgba(32, 24);
    let normal_png = encode_frame(&normal_raw, CaptureFormat::Png).expect("encode normal png");
    let (nw, nh, npixels) =
        decode_preview_rgba(&normal_png, Some(WINDOWS_PREVIEW_MAX_DIMENSION)).expect("normal preview frame");
    assert_eq!((nw, nh), (32, 24));
    assert_eq!(npixels, normal_raw.pixels);
}

#[cfg(target_os = "linux")]
#[test]
fn spa_video_frame_extraction_handles_flags_and_ring_buffer_wrap() {
    use nsh_screen_capture::portal::{
        SPA_CHUNK_FLAG_CORRUPTED, SPA_CHUNK_FLAG_EMPTY, SpaVideoPixelFormat, extract_spa_video_frame_rgba,
    };

    // 2x2 BGRA pixels: P0=(R10,G20,B30,A255), P1=(R40,G50,B60,A200), P2=(R70,G80,B90,A150), P3=(R100,G110,B120,A100).
    let bgra: Vec<u8> = vec![
        30, 20, 10, 255, 60, 50, 40, 200, // row 0
        90, 80, 70, 150, 120, 110, 100, 100, // row 1
    ];
    let expected_rgba: Vec<u8> = vec![
        10, 20, 30, 255, 40, 50, 60, 200, // row 0
        70, 80, 90, 150, 100, 110, 120, 100, // row 1
    ];

    // Corrupted and empty chunks must be skipped.
    assert!(
        extract_spa_video_frame_rgba(
            &bgra,
            SPA_CHUNK_FLAG_CORRUPTED,
            0,
            16,
            8,
            2,
            2,
            SpaVideoPixelFormat::Bgra
        )
        .is_none()
    );
    assert!(
        extract_spa_video_frame_rgba(&bgra, SPA_CHUNK_FLAG_EMPTY, 0, 16, 8, 2, 2, SpaVideoPixelFormat::Bgra)
            .is_none()
    );
    assert!(
        extract_spa_video_frame_rgba(
            &bgra,
            SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY,
            0,
            16,
            8,
            2,
            2,
            SpaVideoPixelFormat::Bgra
        )
        .is_none()
    );

    // Zero-length mapping must be rejected without panicking.
    assert!(extract_spa_video_frame_rgba(&[], 0, 0, 16, 8, 2, 2, SpaVideoPixelFormat::Bgra).is_none());

    // Offset 0, offset == maxsize (16), and offset > maxsize (32) with size > maxsize (64) all work.
    assert_eq!(
        extract_spa_video_frame_rgba(&bgra, 0, 0, 16, 8, 2, 2, SpaVideoPixelFormat::Bgra),
        Some(expected_rgba.clone())
    );
    assert_eq!(
        extract_spa_video_frame_rgba(&bgra, 0, 16, 16, 8, 2, 2, SpaVideoPixelFormat::Bgra),
        Some(expected_rgba.clone())
    );
    assert_eq!(
        extract_spa_video_frame_rgba(&bgra, 0, 32, 64, 8, 2, 2, SpaVideoPixelFormat::Bgra),
        Some(expected_rgba.clone())
    );

    // Ring wrap-around: place row 0 at [8..16] and row 1 at [0..8], with offset = 8 (or 24).
    let mut wrapped = vec![0u8; 16];
    wrapped[8..16].copy_from_slice(&bgra[0..8]);
    wrapped[0..8].copy_from_slice(&bgra[8..16]);
    assert_eq!(
        extract_spa_video_frame_rgba(&wrapped, 0, 8, 16, 8, 2, 2, SpaVideoPixelFormat::Bgra),
        Some(expected_rgba.clone())
    );
    assert_eq!(
        extract_spa_video_frame_rgba(&wrapped, 0, 24, 16, 8, 2, 2, SpaVideoPixelFormat::Bgra),
        Some(expected_rgba)
    );

    // BGRx forces opaque alpha = 255.
    let bgrx_rgba = extract_spa_video_frame_rgba(&bgra, 0, 0, 16, 8, 2, 2, SpaVideoPixelFormat::Bgrx)
        .expect("BGRx decode");
    assert_eq!(&bgrx_rgba[4..8], &[40, 50, 60, 255]);
    assert_eq!(&bgrx_rgba[12..16], &[100, 110, 120, 255]);

    // Zero stride means tightly packed top-down rows (row_bytes = 8).
    assert_eq!(
        extract_spa_video_frame_rgba(&bgra, 0, 0, 16, 0, 2, 2, SpaVideoPixelFormat::Bgra),
        Some(vec![
            10, 20, 30, 255, 40, 50, 60, 200, // row 0
            70, 80, 90, 150, 100, 110, 120, 100, // row 1
        ])
    );

    // Padded 1x2 BGRA ring buffer (stride = +8 and stride = -8) with distinct sentinel padding bytes:
    // offset 0..4: red pixel (BGRA: 10, 20, 240, 255 -> RGBA: 240, 20, 10, 255)
    // offset 4..8: padding (0xAA, 0xBB, 0xCC, 0xDD)
    // offset 8..12: blue pixel (BGRA: 240, 30, 15, 255 -> RGBA: 15, 30, 240, 255)
    // offset 12..16: padding (0x11, 0x22, 0x33, 0x44)
    let padded_ring: Vec<u8> = vec![
        10, 20, 240, 255, 0xAA, 0xBB, 0xCC, 0xDD, // offset 0..8
        240, 30, 15, 255, 0x11, 0x22, 0x33, 0x44, // offset 8..16
    ];
    // Positive stride +8 starting at offset 0 -> row 0 = red (offset 0), row 1 = blue (offset 8).
    assert_eq!(
        extract_spa_video_frame_rgba(&padded_ring, 0, 0, 16, 8, 1, 2, SpaVideoPixelFormat::Bgra),
        Some(vec![240, 20, 10, 255, 15, 30, 240, 255])
    );
    // Negative stride -8 starting at offset 8 in 16-byte ring:
    // contiguous = [blue (0..4), pad (4..8), red (8..12), pad (12..16)].
    // Bottom-up flip yields row 0 = red (offset 0), row 1 = blue (offset 8) with zero padding leakage.
    assert_eq!(
        extract_spa_video_frame_rgba(&padded_ring, 0, 8, 16, -8, 1, 2, SpaVideoPixelFormat::Bgra),
        Some(vec![240, 20, 10, 255, 15, 30, 240, 255])
    );
    // Negative stride -8 starting at offset 0 -> bottom = red, top = blue -> flipped [blue, red].
    assert_eq!(
        extract_spa_video_frame_rgba(&padded_ring, 0, 0, 16, -8, 1, 2, SpaVideoPixelFormat::Bgra),
        Some(vec![15, 30, 240, 255, 240, 20, 10, 255])
    );

    // Invalid non-zero strides whose magnitude is smaller than row_bytes (4) must return None.
    assert!(
        extract_spa_video_frame_rgba(&padded_ring, 0, 0, 16, 2, 1, 2, SpaVideoPixelFormat::Bgra).is_none()
    );
    assert!(
        extract_spa_video_frame_rgba(&padded_ring, 0, 0, 16, -2, 1, 2, SpaVideoPixelFormat::Bgra).is_none()
    );

    // `i32::MIN` stride must never overflow: height=2 exceeds size -> None; height=1 reads row 0 -> Some.
    assert!(
        extract_spa_video_frame_rgba(&padded_ring, 0, 0, 16, i32::MIN, 1, 2, SpaVideoPixelFormat::Bgra)
            .is_none()
    );
    assert_eq!(
        extract_spa_video_frame_rgba(&padded_ring, 0, 0, 16, i32::MIN, 1, 1, SpaVideoPixelFormat::Bgra),
        Some(vec![240, 20, 10, 255])
    );
}

#[test]
fn decode_frame_prop_parses_camel_and_snake_case_and_rejects_mismatch() {
    let raw = make_checkerboard_rgba(8, 6);
    let png = encode_frame(&raw, CaptureFormat::Png).expect("encode png");
    let png_bytes_json: Vec<JsonValue> = png.bytes.iter().map(|&b| JsonValue::from(b)).collect();

    let camel_val: JsonValue = [
        ("width".to_owned(), JsonValue::from(png.width)),
        ("height".to_owned(), JsonValue::from(png.height)),
        ("format".to_owned(), JsonValue::from("png")),
        ("bytes".to_owned(), JsonValue::Array(png_bytes_json.clone())),
        ("timestampMs".to_owned(), JsonValue::from(png.timestamp_ms)),
    ]
    .into_iter()
    .collect();
    let (w, h, pixels) = decode_frame_prop(&camel_val).expect("decode camelCase prop");
    assert_eq!((w, h), (8, 6));
    assert_eq!(pixels, raw.pixels);

    let snake_val: JsonValue = [
        ("width".to_owned(), JsonValue::from(png.width)),
        ("height".to_owned(), JsonValue::from(png.height)),
        ("format".to_owned(), JsonValue::from("png")),
        ("bytes".to_owned(), JsonValue::Array(png_bytes_json.clone())),
        ("timestamp_ms".to_owned(), JsonValue::from(png.timestamp_ms)),
    ]
    .into_iter()
    .collect();
    let (sw, sh, spixels) = decode_frame_prop(&snake_val).expect("decode snake_case prop");
    assert_eq!((sw, sh), (8, 6));
    assert_eq!(spixels, raw.pixels);

    let bad_format_val: JsonValue = [
        ("width".to_owned(), JsonValue::from(png.width)),
        ("height".to_owned(), JsonValue::from(png.height)),
        ("format".to_owned(), JsonValue::from("jpeg")),
        ("bytes".to_owned(), JsonValue::Array(png_bytes_json)),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        decode_frame_prop(&bad_format_val)
            .expect_err("PNG bytes with jpeg format prop must fail")
            .code(),
        "EINVAL"
    );
}

fn encode_base64_std(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[test]
fn decode_frame_prop_supports_uint8array_object_and_base64_bytes() {
    // 1x1 red RGBA frame serialized as `nsh-js` Uint8Array numeric-keyed JSON object.
    let rgba_obj_bytes: JsonValue = [
        ("0".to_owned(), JsonValue::from(255u8)),
        ("1".to_owned(), JsonValue::from(0u8)),
        ("2".to_owned(), JsonValue::from(0u8)),
        ("3".to_owned(), JsonValue::from(255u8)),
    ]
    .into_iter()
    .collect();
    let rgba_prop: JsonValue = [
        ("width".to_owned(), JsonValue::from(1u32)),
        ("height".to_owned(), JsonValue::from(1u32)),
        ("format".to_owned(), JsonValue::from("rgba")),
        ("bytes".to_owned(), rgba_obj_bytes),
    ]
    .into_iter()
    .collect();
    let (w, h, pixels) = decode_frame_prop(&rgba_prop).expect("decode Uint8Array numeric-keyed object");
    assert_eq!((w, h), (1, 1));
    assert_eq!(pixels, vec![255, 0, 0, 255]);

    // Real encoded PNG as numeric-keyed object and as base64 string (plus all padding lengths).
    let raw = make_checkerboard_rgba(16, 12);
    let png = encode_frame(&raw, CaptureFormat::Png).expect("encode png");
    let png_obj_bytes: JsonValue = png
        .bytes
        .iter()
        .enumerate()
        .map(|(i, &b)| (i.to_string(), JsonValue::from(b)))
        .collect();
    let png_obj_prop: JsonValue = [
        ("width".to_owned(), JsonValue::from(png.width)),
        ("height".to_owned(), JsonValue::from(png.height)),
        ("format".to_owned(), JsonValue::from("png")),
        ("bytes".to_owned(), png_obj_bytes),
    ]
    .into_iter()
    .collect();
    let (pw, ph, png_obj_pixels) = decode_frame_prop(&png_obj_prop).expect("decode PNG Uint8Array object");
    assert_eq!((pw, ph), (16, 12));
    assert_eq!(png_obj_pixels, raw.pixels);

    let png_b64_prop: JsonValue = [
        ("width".to_owned(), JsonValue::from(png.width)),
        ("height".to_owned(), JsonValue::from(png.height)),
        ("format".to_owned(), JsonValue::from("png")),
        ("bytes".to_owned(), JsonValue::from(encode_base64_std(&png.bytes))),
    ]
    .into_iter()
    .collect();
    let (bw, bh, png_b64_pixels) = decode_frame_prop(&png_b64_prop).expect("decode PNG base64 string");
    assert_eq!((bw, bh), (16, 12));
    assert_eq!(png_b64_pixels, raw.pixels);

    // 1x1 RGBA (4 bytes -> `==` padding) and 1x2 RGBA (8 bytes -> `=` padding) and 1x3 RGBA (12 bytes -> no padding).
    for height in [1u32, 2, 3] {
        let solid = make_solid_rgba(1, height, [12, 34, 56, 255]);
        let prop: JsonValue = [
            ("width".to_owned(), JsonValue::from(1u32)),
            ("height".to_owned(), JsonValue::from(height)),
            ("format".to_owned(), JsonValue::from("rgba")),
            ("bytes".to_owned(), JsonValue::from(encode_base64_std(&solid.pixels))),
        ]
        .into_iter()
        .collect();
        let (sw, sh, decoded) = decode_frame_prop(&prop).expect("decode padded base64 RGBA");
        assert_eq!((sw, sh), (1, height));
        assert_eq!(decoded, solid.pixels);
    }

    // Invalid / gapped / non-canonical / out-of-range indexed objects must fail with EINVAL.
    let invalid_bytes_cases: Vec<JsonValue> = vec![
        // Missing index "1" (gap)
        [
            ("0".to_owned(), JsonValue::from(255u8)),
            ("2".to_owned(), JsonValue::from(0u8)),
            ("3".to_owned(), JsonValue::from(255u8)),
        ]
        .into_iter()
        .collect(),
        // Leading zero key "00"
        [
            ("00".to_owned(), JsonValue::from(255u8)),
            ("1".to_owned(), JsonValue::from(0u8)),
            ("2".to_owned(), JsonValue::from(0u8)),
            ("3".to_owned(), JsonValue::from(255u8)),
        ]
        .into_iter()
        .collect(),
        // Out-of-range byte value 256
        [
            ("0".to_owned(), JsonValue::from(256u16)),
            ("1".to_owned(), JsonValue::from(0u8)),
            ("2".to_owned(), JsonValue::from(0u8)),
            ("3".to_owned(), JsonValue::from(255u8)),
        ]
        .into_iter()
        .collect(),
        // Non-numeric key
        [("foo".to_owned(), JsonValue::from(1u8))].into_iter().collect(),
        // Invalid base64 strings
        JsonValue::from("not-valid-base64!"),
        JsonValue::from("ABC"),
        JsonValue::from("AA=A"),
        // Non-zero trailing pad bits (`AB==` has low 4 bits of 'B' = 1 != 0)
        JsonValue::from("AB=="),
    ];

    for bad_bytes in invalid_bytes_cases {
        let prop: JsonValue = [
            ("width".to_owned(), JsonValue::from(1u32)),
            ("height".to_owned(), JsonValue::from(1u32)),
            ("format".to_owned(), JsonValue::from("rgba")),
            ("bytes".to_owned(), bad_bytes),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            decode_frame_prop(&prop)
                .expect_err("invalid frame bytes encoding must fail")
                .code(),
            "EINVAL"
        );
    }
}

#[cfg(unix)]
#[test]
fn encode_and_write_frame_rejects_unix_socket_fifo_and_directory() {
    let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_solid_rgba(16, 12, [100, 150, 200, 255]);

    // Existing Unix domain socket must be rejected with EINVAL and stay connectable.
    let sock_path = allowed_root.join("live.sock");
    let _listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let sock_err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &sock_path.to_string_lossy(), &sys)
        .expect_err("writing onto Unix socket must fail");
    assert_eq!(sock_err.code(), "EINVAL");
    UnixStream::connect(&sock_path).expect("Unix socket must remain intact and connectable");

    // Existing directory must be rejected with EISDIR.
    let dir_path = allowed_root.join("existing_dir");
    std::fs::create_dir(&dir_path).expect("create dir");
    let dir_err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &dir_path.to_string_lossy(), &sys)
        .expect_err("writing onto directory must fail");
    assert_eq!(dir_err.code(), "EISDIR");
    assert!(dir_path.is_dir());

    // Existing FIFO must be rejected with EINVAL and remain a FIFO.
    let fifo_path = allowed_root.join("named.fifo");
    let mkfifo_status = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo_status.success(), "mkfifo must succeed");
    let fifo_err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &fifo_path.to_string_lossy(), &sys)
        .expect_err("writing onto FIFO must fail");
    assert_eq!(fifo_err.code(), "EINVAL");
    assert!(
        std::fs::symlink_metadata(&fifo_path)
            .expect("fifo metadata")
            .file_type()
            .is_fifo(),
        "FIFO must remain intact"
    );
}

#[test]
fn trailing_directory_separator_and_dot_paths_rejected_without_creating_file() {
    let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
    let outside_dir = tempfile::tempdir().expect("outside tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let outside_root = access_canonicalize(outside_dir.path()).expect("canon outside");
    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_solid_rgba(16, 12, [40, 180, 90, 255]);

    // Non-existent path ending in `/` must be rejected without creating a regular file.
    let slash_path = format!("{}/new_captures/", allowed_root.display());
    assert_eq!(
        encode_and_write_frame(&raw, None, CaptureFormat::Png, &slash_path, &sys)
            .expect_err("trailing slash non-existent path must fail")
            .code(),
        "EINVAL"
    );
    assert!(
        !allowed_root.join("new_captures").exists(),
        "trailing slash path must not create a file or directory"
    );

    // Non-existent path ending in `/.` must be rejected without creating a regular file.
    let dot_path = format!("{}/new_captures_dot/.", allowed_root.display());
    assert_eq!(
        encode_and_write_frame(&raw, None, CaptureFormat::Png, &dot_path, &sys)
            .expect_err("trailing /. non-existent path must fail")
            .code(),
        "EINVAL"
    );
    assert!(!allowed_root.join("new_captures_dot").exists());

    // Existing directory with or without trailing `/` / `/.` still returns EISDIR.
    let existing_dir = allowed_root.join("existing_dir");
    std::fs::create_dir(&existing_dir).expect("create existing_dir");
    for candidate in [
        existing_dir.to_string_lossy().into_owned(),
        format!("{}/", existing_dir.display()),
        format!("{}/.", existing_dir.display()),
    ] {
        assert_eq!(
            encode_and_write_frame(&raw, None, CaptureFormat::Png, &candidate, &sys)
                .expect_err("existing directory must return EISDIR")
                .code(),
            "EISDIR"
        );
    }

    // Unauthorized directory-suffixed path still returns ERR_ACCESS_DENIED.
    let outside_slash = format!("{}/forbidden/", outside_root.display());
    assert_eq!(
        encode_and_write_frame(&raw, None, CaptureFormat::Png, &outside_slash, &sys)
            .expect_err("unauthorized trailing slash path must return ACCESS_DENIED")
            .code(),
        codes::ACCESS_DENIED
    );

    // Normal nested file path auto-creates parent directories and writes cleanly.
    let nested_file = allowed_root.join("child").join("shot.png");
    let written =
        encode_and_write_frame(&raw, None, CaptureFormat::Png, &nested_file.to_string_lossy(), &sys)
            .expect("nested child/shot.png must auto-create parent dir and succeed");
    assert_eq!(PathBuf::from(&written.path), nested_file);
    assert!(nested_file.is_file());
}

#[cfg(unix)]
#[test]
fn deterministic_special_file_error_fails_immediately_even_when_dir_locked() {
    let dir = tempfile::tempdir().expect("locked special-file tempdir");
    let root = access_canonicalize(dir.path()).expect("canon dir");
    let sys = make_write_system(vec![root.to_string_lossy().into_owned()]);
    let raw = make_solid_rgba(16, 12, [100, 150, 200, 255]);

    let sock_path = root.join("locked.sock");
    let _listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let fifo_path = root.join("locked.fifo");
    let mkfifo_status = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo_status.success());

    // Hold an external exclusive lock on the directory.
    let external_lock = std::fs::File::open(&root).expect("open dir");
    external_lock.lock().expect("lock dir externally");

    // Socket, FIFO, and embedded-NUL targets must fail immediately with EINVAL without waiting 5s.
    let start_nul = Instant::now();
    let nul_path = format!("{}/bad\0.png", root.display());
    let nul_err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &nul_path, &sys)
        .expect_err("NUL byte target must fail immediately");
    assert_eq!(nul_err.code(), "EINVAL");
    assert!(
        start_nul.elapsed() < Duration::from_secs(2),
        "NUL path rejection waited on dir lock: {:?}",
        start_nul.elapsed()
    );

    let start_sock = Instant::now();
    let sock_err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &sock_path.to_string_lossy(), &sys)
        .expect_err("socket target must fail immediately");
    assert_eq!(sock_err.code(), "EINVAL");
    assert!(
        start_sock.elapsed() < Duration::from_secs(2),
        "socket rejection waited on dir lock: {:?}",
        start_sock.elapsed()
    );
    UnixStream::connect(&sock_path).expect("socket must remain connectable");

    let start_fifo = Instant::now();
    let fifo_err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &fifo_path.to_string_lossy(), &sys)
        .expect_err("FIFO target must fail immediately");
    assert_eq!(fifo_err.code(), "EINVAL");
    assert!(
        start_fifo.elapsed() < Duration::from_secs(2),
        "FIFO rejection waited on dir lock: {:?}",
        start_fifo.elapsed()
    );
    assert!(
        std::fs::symlink_metadata(&fifo_path)
            .expect("fifo metadata")
            .file_type()
            .is_fifo()
    );
}

#[cfg(unix)]
#[test]
fn unix_readable_and_0300_writers_share_same_dev_ino_lock() {
    let dir = tempfile::tempdir().expect("shared dev_ino tempdir");
    let root = access_canonicalize(dir.path()).expect("canon dir");
    let _restore = ChmodRestoreGuard {
        path: root.clone(),
        mode: 0o700,
    };

    let sys = make_write_system(vec![root.to_string_lossy().into_owned()]);
    let red = make_solid_rgba(16, 12, [220, 20, 20, 255]);
    let seed = root.join("seed.png");
    encode_and_write_frame(&red, None, CaptureFormat::Png, &seed.to_string_lossy(), &sys)
        .expect("seed write must create shared (dev, ino) lock file");

    // Lock the shared (dev, ino) lock file read-only externally and confirm BOTH readable (0700)
    // and non-readable (0300) writers serialize on that exact same lock inode.
    let meta = std::fs::metadata(&root).expect("dir metadata");
    let lock_name = format!("nsh-screen-capture-dir-{:016x}-{:016x}.lock", meta.dev(), meta.ino());
    let shared_lock_path = std::path::Path::new("/tmp").join(&lock_name);
    let external_dev_ino_lock = std::fs::OpenOptions::new()
        .read(true)
        .open(&shared_lock_path)
        .expect("open shared (dev, ino) lock file read-only");
    external_dev_ino_lock
        .lock()
        .expect("flock shared (dev, ino) lock file read-only");

    // Readable (0700) writer must respect the shared (dev, ino) lock.
    let err_readable = encode_and_write_frame(
        &red,
        None,
        CaptureFormat::Png,
        &root.join("blocked_readable.png").to_string_lossy(),
        &sys,
    )
    .expect_err("readable 0700 writer must wait on shared (dev, ino) lock and time out");
    assert_eq!(err_readable.code(), "ETIMEDOUT");

    // Non-readable (0300) writer must also wait on the exact same shared (dev, ino) lock.
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o300)).expect("chmod 0300");
    let err_0300 = encode_and_write_frame(
        &red,
        None,
        CaptureFormat::Png,
        &root.join("blocked_0300.png").to_string_lossy(),
        &sys,
    )
    .expect_err("non-readable 0300 writer must wait on shared (dev, ino) lock and time out");
    assert_eq!(err_0300.code(), "ETIMEDOUT");

    // Releasing the shared (dev, ino) lock immediately unblocks writes in 0300 mode.
    drop(external_dev_ino_lock);
    encode_and_write_frame(
        &red,
        None,
        CaptureFormat::Png,
        &root.join("ok_0300.png").to_string_lossy(),
        &sys,
    )
    .expect("0300 write must succeed after releasing shared (dev, ino) lock");
}

#[cfg(unix)]
#[test]
fn symlink_relocation_during_lock_wait_locks_new_parent_before_writing() {
    let outer = tempfile::tempdir().expect("relocation tempdir");
    let root = access_canonicalize(outer.path()).expect("canon outer");
    let dir_a = root.join("dir_a");
    let dir_b = root.join("dir_b");
    std::fs::create_dir(&dir_a).expect("create dir_a");
    std::fs::create_dir(&dir_b).expect("create dir_b");

    let current_link = root.join("current");
    std::os::unix::fs::symlink(&dir_a, &current_link).expect("symlink current -> dir_a");

    // Hold external locks on BOTH dir_a and dir_b.
    let lock_a = std::fs::File::open(&dir_a).expect("open dir_a");
    lock_a.lock().expect("lock dir_a");
    let lock_b = std::fs::File::open(&dir_b).expect("open dir_b");
    lock_b.lock().expect("lock dir_b");

    let root_str = root.to_string_lossy().into_owned();
    let target_via_link = current_link.join("shot.png").to_string_lossy().into_owned();
    let red = make_solid_rgba(16, 12, [215, 30, 40, 255]);
    let expected_pixels = red.pixels.clone();
    let writer = thread::spawn(move || {
        let sys = make_write_system(vec![root_str]);
        encode_and_write_frame(&red, None, CaptureFormat::Png, &target_via_link, &sys)
    });

    // Wait for writer to pre-authorize `dir_a/shot.png` and block on `dir_a`'s lock,
    // then atomically switch `current -> dir_b` and release `dir_a`.
    thread::sleep(Duration::from_millis(150));
    let tmp_link = root.join("current.next");
    std::os::unix::fs::symlink(&dir_b, &tmp_link).expect("symlink current.next -> dir_b");
    std::fs::rename(&tmp_link, &current_link).expect("atomically switch current -> dir_b");
    drop(lock_a);

    // While `dir_b` is still locked, writer MUST NOT write into unlocked `dir_b`.
    thread::sleep(Duration::from_millis(250));
    assert!(
        !dir_b.join("shot.png").exists(),
        "writer must acquire dir_b's lock before writing after symlink relocation"
    );
    assert!(!dir_a.join("shot.png").exists());

    // Releasing `dir_b` allows the writer to acquire `dir_b`'s lock and commit cleanly.
    drop(lock_b);
    let written = writer
        .join()
        .expect("writer thread panicked")
        .expect("writer must succeed once dir_b lock is released");
    assert_eq!(PathBuf::from(&written.path), dir_b.join("shot.png"));
    assert!(!dir_a.join("shot.png").exists());

    let (_, _, decoded) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 16,
        height: 12,
        format: CaptureFormat::Png,
        bytes: std::fs::read(dir_b.join("shot.png")).expect("read dir_b/shot.png"),
        timestamp_ms: 0.0,
    })
    .expect("decode dir_b/shot.png");
    assert_eq!(decoded, expected_pixels);
}

#[cfg(target_os = "linux")]
#[test]
fn directory_rotation_mid_write_leaves_no_stray_temp_files() {
    let outer = tempfile::tempdir().expect("rotation tempdir");
    let root = access_canonicalize(outer.path()).expect("canon rotation root");
    let current = root.join("current");
    let archive = root.join("archive");
    std::fs::create_dir(&current).expect("create current dir");

    let exe = std::env::current_exe().expect("current test executable");
    let target = current.join("shot.rgba");
    let child = Command::new(&exe)
        .args(["--exact", "subprocess_test_runner", "--nocapture"])
        .env("NSH_SC_TEST_CASE", "directory_rotation_writer")
        .env("NSH_SC_SHARED_ROOT", &root)
        .env("NSH_SC_OUT_PATH", &target)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rotation writer subprocess");

    let pid = child.id();
    let expected_tmp = current.join(format!(".nsh-capture.tmp.{pid}.1"));
    let observe_deadline = Instant::now() + Duration::from_secs(10);
    while !expected_tmp.exists() && !target.exists() && Instant::now() < observe_deadline {
        std::hint::spin_loop();
    }

    let pid_str = pid.to_string();
    let _ = Command::new("kill").args(["-STOP", &pid_str]).status();
    let rotated = if current.exists() && !archive.exists() {
        std::fs::rename(&current, &archive).expect("rotate current -> archive");
        std::fs::create_dir(&current).expect("recreate empty current");
        true
    } else {
        false
    };
    let _ = Command::new("kill").args(["-CONT", &pid_str]).status();

    let output = child.wait_with_output().expect("wait rotation writer");
    assert!(
        output.status.success(),
        "rotation writer failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(rotated, "test must have rotated current -> archive");

    // Neither `archive` nor `current` may contain any leftover `.nsh-capture.tmp.*` file.
    for dir in [&archive, &current] {
        for entry in std::fs::read_dir(dir).expect("read rotated dir") {
            let name = entry.expect("dir entry").file_name();
            let name_str = name.to_string_lossy();
            assert!(
                !name_str.starts_with(".nsh-capture.tmp."),
                "stray temp file `{name_str}` left behind in {}",
                dir.display()
            );
        }
    }

    // The final output file exists in either `archive` (if rename finished before SIGSTOP)
    // or `current` (if rotated mid-write and retried cleanly) with exact intact RGBA pixels.
    let final_path = if target.is_file() {
        target
    } else {
        archive.join("shot.rgba")
    };
    let bytes = std::fs::read(&final_path).expect("read final output");
    assert_eq!(bytes.len(), 2048 * 2048 * 4);
    assert_eq!(&bytes[0..4], &[210, 45, 30, 255]);
    assert_eq!(&bytes[bytes.len() - 4..], &[210, 45, 30, 255]);
}

#[test]
fn placeholder_datadir_path_succeeds_in_cross_process_temp_name_race() {
    let data_dir = tempfile::tempdir().expect("datadir tempdir");
    let data_root = access_canonicalize(data_dir.path()).expect("canon datadir");
    let captures_dir = data_root.join("captures");
    std::fs::create_dir(&captures_dir).expect("create captures dir");

    let exe = std::env::current_exe().expect("current test executable");
    let spawn_writer = |case: &str, out_path: &str| {
        Command::new(&exe)
            .args(["--exact", "subprocess_test_runner", "--nocapture"])
            .env("NSH_SC_TEST_CASE", case)
            .env("NSH_SC_DATA_DIR", &data_root)
            .env("NSH_SC_OUT_PATH", out_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn datadir writer")
    };

    let child_a = spawn_writer("datadir_writer_a", "${dataDir}/captures/proc_a.png");
    let pid_a = child_a.id();
    let placeholder_b = format!("${{dataDir}}/captures/.nsh-capture.tmp.{pid_a}.1");
    let disk_path_a = captures_dir.join("proc_a.png");
    let disk_path_b = captures_dir.join(format!(".nsh-capture.tmp.{pid_a}.1"));

    let observe_deadline = Instant::now() + Duration::from_secs(5);
    while !disk_path_b.exists() && !disk_path_a.exists() && Instant::now() < observe_deadline {
        thread::sleep(Duration::from_millis(1));
    }

    let child_b = spawn_writer("datadir_capture_to_file_b", &placeholder_b);
    let out_a = child_a.wait_with_output().expect("wait datadir_writer_a");
    let out_b = child_b
        .wait_with_output()
        .expect("wait datadir_capture_to_file_b");
    assert!(
        out_a.status.success(),
        "datadir_writer_a failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        out_b.status.success(),
        "datadir_capture_to_file_b failed: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    let (_, _, decoded_a) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 256,
        height: 256,
        format: CaptureFormat::Png,
        bytes: std::fs::read(&disk_path_a).expect("read datadir proc_a.png"),
        timestamp_ms: 0.0,
    })
    .expect("decode datadir proc_a.png");
    let (_, _, decoded_b) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 8,
        height: 6,
        format: CaptureFormat::Png,
        bytes: std::fs::read(&disk_path_b).expect("read datadir capture_to_file_b"),
        timestamp_ms: 0.0,
    })
    .expect("decode datadir capture_to_file_b");
    assert_eq!(decoded_a, make_solid_rgba(256, 256, [230, 20, 20, 255]).pixels);
    assert_eq!(decoded_b, make_checkerboard_rgba(8, 6).pixels);

    // Unauthorized placeholder sibling path must still be rejected.
    let sys = make_write_system_with_data_dir(vec!["${dataDir}/captures".to_owned()], Some(data_root));
    let raw = make_solid_rgba(8, 6, [10, 20, 30, 255]);
    assert_eq!(
        encode_and_write_frame(&raw, None, CaptureFormat::Png, "${dataDir}/other/leak.png", &sys)
            .expect_err("unauthorized placeholder path must fail")
            .code(),
        codes::ACCESS_DENIED
    );
}

#[test]
fn invalid_region_rejected_before_invoking_backend_capture() {
    run_subprocess_case("invalid_region_precheck", Duration::from_secs(10), |_| {});
}

#[test]
fn oversized_region_rejected_before_backend_or_capture() {
    run_subprocess_case("oversized_region_precheck", Duration::from_secs(10), |_| {});
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn capture_to_file_rejects_non_utf8_canonical_target_before_backend_or_capture() {
    run_subprocess_case("non_utf8_capture_to_file_precheck", Duration::from_secs(10), |_| {});
}

#[cfg(target_os = "linux")]
#[test]
fn same_directory_symlink_switch_keeps_returned_path_and_target_consistent() {
    let outer = tempfile::tempdir().expect("symlink switch tempdir");
    let root = access_canonicalize(outer.path()).expect("canon switch root");
    let exe = std::env::current_exe().expect("current test executable");

    let target_a = root.join("a.rgba");
    let target_b = root.join("b.rgba");
    let current_link = root.join("current.rgba");
    let result_file = root.join("result_path.txt");
    let sentinel_a = b"sentinel-a-preserved";
    let sentinel_b = b"sentinel-b-preserved";
    std::fs::write(&target_a, sentinel_a).expect("seed a.rgba");
    std::fs::write(&target_b, sentinel_b).expect("seed b.rgba");
    std::os::unix::fs::symlink(&target_a, &current_link).expect("link current -> a");

    let child = Command::new(&exe)
        .args(["--exact", "subprocess_test_runner", "--nocapture"])
        .env("NSH_SC_TEST_CASE", "same_dir_symlink_writer")
        .env("NSH_SC_SHARED_ROOT", &root)
        .env("NSH_SC_OUT_PATH", &current_link)
        .env("NSH_SC_RESULT_FILE", &result_file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn same-dir symlink writer");

    let pid = child.id();
    let expected_tmp = root.join(format!(".nsh-capture.tmp.{pid}.1"));
    let observe_deadline = Instant::now() + Duration::from_secs(10);
    while !expected_tmp.exists() && !result_file.exists() && Instant::now() < observe_deadline {
        std::hint::spin_loop();
    }

    let pid_str = pid.to_string();
    let _ = Command::new("kill").args(["-STOP", &pid_str]).status();
    let replacement = root.join("current.rgba.next");
    std::os::unix::fs::symlink(&target_b, &replacement).expect("link replacement -> b");
    std::fs::rename(&replacement, &current_link).expect("atomically switch current -> b");
    let _ = Command::new("kill").args(["-CONT", &pid_str]).status();

    let output = child.wait_with_output().expect("wait same-dir symlink writer");
    assert!(
        output.status.success(),
        "same_dir_symlink_writer failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    for entry in std::fs::read_dir(&root).expect("read switch root") {
        let name = entry.expect("dir entry").file_name();
        let name_str = name.to_string_lossy();
        assert!(
            !name_str.starts_with(".nsh-capture.tmp."),
            "stray temp file `{name_str}` left behind after same-dir symlink switch"
        );
    }

    let returned_path = PathBuf::from(
        std::fs::read_to_string(&result_file)
            .expect("read recorded result path")
            .trim(),
    );
    assert!(
        returned_path == target_a || returned_path == target_b,
        "unexpected returned canonical path: {}",
        returned_path.display()
    );
    let written_bytes = std::fs::read(&returned_path).expect("read returned target");
    assert_eq!(written_bytes.len(), 2048 * 2048 * 4);
    assert_eq!(&written_bytes[0..4], &[40, 180, 90, 255]);
    assert_eq!(&written_bytes[written_bytes.len() - 4..], &[40, 180, 90, 255]);
    if returned_path == target_b {
        assert_eq!(
            std::fs::read(&target_a).expect("read untouched a.rgba"),
            sentinel_a,
            "switching to b.rgba must leave a.rgba untouched"
        );
    } else {
        assert_eq!(
            std::fs::read(&target_b).expect("read untouched b.rgba"),
            sentinel_b,
            "completing into a.rgba must leave b.rgba untouched"
        );
    }

    // Control: switching same-directory symlink mid-write to a non-UTF-8 target must either
    // fail cleanly with EINVAL (leaving both files untouched) or have finished into a2 before stop.
    let target_a2 = root.join("a2.rgba");
    let target_non_utf8 = root.join(OsString::from_vec(b"non_utf8_\xff.rgba".to_vec()));
    let current2_link = root.join("current2.rgba");
    let result2_file = root.join("result2_status.txt");
    let sentinel_a2 = b"sentinel-a2-preserved";
    let sentinel_non_utf8 = b"sentinel-non-utf8-preserved";
    std::fs::write(&target_a2, sentinel_a2).expect("seed a2.rgba");
    std::fs::write(&target_non_utf8, sentinel_non_utf8).expect("seed non-utf8 target");
    std::os::unix::fs::symlink(&target_a2, &current2_link).expect("link current2 -> a2");

    let child2 = Command::new(&exe)
        .args(["--exact", "subprocess_test_runner", "--nocapture"])
        .env("NSH_SC_TEST_CASE", "same_dir_symlink_non_utf8_writer")
        .env("NSH_SC_SHARED_ROOT", &root)
        .env("NSH_SC_OUT_PATH", &current2_link)
        .env("NSH_SC_RESULT_FILE", &result2_file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn non-utf8 symlink switch writer");

    let pid2 = child2.id();
    let expected_tmp2 = root.join(format!(".nsh-capture.tmp.{pid2}.1"));
    let deadline2 = Instant::now() + Duration::from_secs(10);
    while !expected_tmp2.exists() && !result2_file.exists() && Instant::now() < deadline2 {
        std::hint::spin_loop();
    }

    let pid2_str = pid2.to_string();
    let _ = Command::new("kill").args(["-STOP", &pid2_str]).status();
    let replacement2 = root.join("current2.rgba.next");
    std::os::unix::fs::symlink(&target_non_utf8, &replacement2).expect("link replacement2 -> non-utf8");
    std::fs::rename(&replacement2, &current2_link).expect("atomically switch current2 -> non-utf8");
    let _ = Command::new("kill").args(["-CONT", &pid2_str]).status();

    let output2 = child2
        .wait_with_output()
        .expect("wait non-utf8 symlink switch writer");
    assert!(
        output2.status.success(),
        "same_dir_symlink_non_utf8_writer failed with {}\nstdout:\n{}\nstderr:\n{}",
        output2.status,
        String::from_utf8_lossy(&output2.stdout),
        String::from_utf8_lossy(&output2.stderr),
    );
    for entry in std::fs::read_dir(&root).expect("read switch root after non-utf8 test") {
        let name = entry.expect("dir entry").file_name();
        let name_str = name.to_string_lossy();
        assert!(
            !name_str.starts_with(".nsh-capture.tmp."),
            "stray temp file `{name_str}` left behind after non-UTF-8 symlink switch"
        );
    }
    assert_eq!(
        std::fs::read(&target_non_utf8).expect("non-utf8 target must remain untouched"),
        sentinel_non_utf8
    );
    let outcome2 = std::fs::read_to_string(&result2_file).expect("read result2 outcome");
    if let Some(code) = outcome2.trim().strip_prefix("ERR:") {
        assert_eq!(code, "EINVAL");
        assert_eq!(
            std::fs::read(&target_a2).expect("a2 must remain untouched on EINVAL"),
            sentinel_a2
        );
    } else if let Some(ok_path) = outcome2.trim().strip_prefix("OK:") {
        assert_eq!(PathBuf::from(ok_path), target_a2);
        let bytes = std::fs::read(&target_a2).expect("read finished a2");
        assert_eq!(bytes.len(), 2048 * 2048 * 4);
    } else {
        panic!("unexpected outcome2: {outcome2}");
    }
}

#[cfg(unix)]
#[test]
fn unix_shared_lock_path_fifo_fails_fast_without_blocking() {
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let allowed_dir = tempfile::tempdir().expect("fifo lock tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon fifo lock dir");
    let custom_tmpdir = tempfile::tempdir().expect("distinct tmpdir for fifo test");
    let meta = std::fs::metadata(&allowed_root).expect("metadata allowed_root");
    let shared_tmp = std::path::Path::new("/tmp");
    let lock_dir = if shared_tmp.is_dir() {
        shared_tmp.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    let lock_path =
        lock_dir.join(format!("nsh-screen-capture-dir-{:016x}-{:016x}.lock", meta.dev(), meta.ino()));
    let _ = std::fs::remove_file(&lock_path);

    let status = Command::new("mkfifo")
        .arg(&lock_path)
        .status()
        .expect("invoke mkfifo on shared lock path");
    assert!(status.success(), "mkfifo failed for {}", lock_path.display());
    let guard = RemoveOnDrop(lock_path.clone());

    run_subprocess_case("shared_lock_fifo_fast_fail", Duration::from_secs(5), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("TMPDIR", custom_tmpdir.path());
    });

    let fifo_meta = std::fs::symlink_metadata(&lock_path).expect("fifo must remain intact");
    assert!(fifo_meta.file_type().is_fifo());

    drop(guard);

    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_solid_rgba(8, 8, [12, 34, 56, 255]);
    let ok_path = allowed_root.join("after_fifo_removed.png");
    let written = encode_and_write_frame(&raw, None, CaptureFormat::Png, &ok_path.to_string_lossy(), &sys)
        .expect("write must succeed once FIFO at shared lock path is removed");
    assert_eq!(PathBuf::from(&written.path), ok_path);
}

#[cfg(unix)]
#[test]
fn overlong_filename_fails_fast_even_when_directory_is_locked() {
    let data_dir = tempfile::tempdir().expect("overlong datadir");
    let data_root = access_canonicalize(data_dir.path()).expect("canon overlong datadir");
    let captures_dir = data_root.join("captures");
    std::fs::create_dir(&captures_dir).expect("create captures dir");
    let blocker_file = captures_dir.join("not_a_dir.txt");
    std::fs::write(&blocker_file, b"regular-file").expect("seed non-dir ancestor");

    // Hold both the shared (dev, ino) lock file and the directory FD lock externally so any
    // spurious lock-retry path would block for the full 5s DIR_LOCK_TIMEOUT and return ETIMEDOUT.
    let meta = std::fs::metadata(&captures_dir).expect("captures metadata");
    let shared_tmp = std::path::Path::new("/tmp");
    let lock_dir = if shared_tmp.is_dir() {
        shared_tmp.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    let shared_lock_path =
        lock_dir.join(format!("nsh-screen-capture-dir-{:016x}-{:016x}.lock", meta.dev(), meta.ino()));
    let shared_lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&shared_lock_path)
        .expect("open shared lock file");
    shared_lock_file.lock().expect("lock shared lock file");
    let dir_fd = std::fs::File::open(&captures_dir).expect("open captures dir");
    dir_fd.lock().expect("lock captures dir");

    run_subprocess_case("overlong_filename_under_lock", Duration::from_secs(5), |cmd| {
        cmd.env("NSH_SC_DATA_DIR", &data_root);
    });

    drop(dir_fd);
    drop(shared_lock_file);

    // Control: after unlocking, a 255-byte filename succeeds cleanly.
    let sys = make_write_system_with_data_dir(vec!["${dataDir}/captures".to_owned()], Some(data_root));
    let valid_255 = format!("{}.png", "b".repeat(251));
    assert_eq!(valid_255.len(), 255);
    let raw = make_solid_rgba(8, 8, [90, 120, 150, 255]);
    let written = encode_and_write_frame(
        &raw,
        None,
        CaptureFormat::Png,
        &format!("${{dataDir}}/captures/{valid_255}"),
        &sys,
    )
    .expect("255-byte filename must succeed once directory is unlocked");
    assert_eq!(PathBuf::from(&written.path), captures_dir.join(&valid_255));
}

#[cfg(unix)]
#[test]
fn nested_parent_creation_never_follows_external_symlink_under_rotation() {
    let allowed_dir = tempfile::tempdir().expect("allowed root tempdir");
    let outside_dir = tempfile::tempdir().expect("outside root tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed root");
    let outside_root = access_canonicalize(outside_dir.path()).expect("canon outside root");
    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_solid_rgba(8, 8, [30, 140, 220, 255]);

    // Direct escape: existing intermediate symlink pointing outside must be rejected without
    // creating any subdirectory in `outside_root`.
    let mid_sym = allowed_root.join("mid_sym");
    std::os::unix::fs::symlink(&outside_root, &mid_sym).expect("create external symlink");
    let escaped_nested = mid_sym.join("escaped_l1").join("escaped_l2").join("shot.png");
    let err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &escaped_nested.to_string_lossy(), &sys)
        .expect_err("nested path through external symlink must be denied");
    assert_eq!(err.code(), codes::ACCESS_DENIED);
    assert_eq!(
        std::fs::read_dir(&outside_root)
            .expect("read outside_root")
            .count(),
        0,
        "external directory must remain empty after denied nested write"
    );

    // Concurrent race: independent subprocess rapidly swaps `allowed_root/slot` between a real
    // directory and a symlink to `outside_root` while we attempt nested writes beneath `slot`.
    let slot_path = allowed_root.join("slot");
    std::fs::create_dir(&slot_path).expect("create initial slot dir");
    let stop_flag = allowed_root.join("stop_rotator");
    let exe = std::env::current_exe().expect("current test executable");
    let rotator = Command::new(&exe)
        .args(["--exact", "subprocess_test_runner", "--nocapture"])
        .env("NSH_SC_TEST_CASE", "ancestor_symlink_rotator")
        .env("NSH_SC_SLOT_PATH", &slot_path)
        .env("NSH_SC_OUTSIDE_ROOT", &outside_root)
        .env("NSH_SC_STOP_FLAG", &stop_flag)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ancestor symlink rotator");

    for round in 0..40usize {
        let nested = slot_path
            .join(format!("l1_{round}"))
            .join(format!("l2_{round}"))
            .join("shot.png");
        let _ = encode_and_write_frame(&raw, None, CaptureFormat::Png, &nested.to_string_lossy(), &sys);
    }

    std::fs::write(&stop_flag, b"stop").expect("signal rotator stop");
    let rot_out = rotator.wait_with_output().expect("wait rotator exit");
    assert!(
        rot_out.status.success(),
        "rotator failed: {}",
        String::from_utf8_lossy(&rot_out.stderr)
    );
    assert_eq!(
        std::fs::read_dir(&outside_root)
            .expect("read outside_root after rotation race")
            .count(),
        0,
        "external directory must never receive directories or files during ancestor symlink rotation"
    );

    // Control: stable nested directory creation inside the authorized root succeeds cleanly.
    let stable_nested = allowed_root
        .join("stable")
        .join("deep")
        .join("nested")
        .join("shot.png");
    let written =
        encode_and_write_frame(&raw, None, CaptureFormat::Png, &stable_nested.to_string_lossy(), &sys)
            .expect("stable authorized nested write must succeed");
    assert_eq!(PathBuf::from(&written.path), stable_nested);
    let (_, _, decoded) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 8,
        height: 8,
        format: CaptureFormat::Png,
        bytes: std::fs::read(&stable_nested).expect("read stable nested png"),
        timestamp_ms: 0.0,
    })
    .expect("decode stable nested png");
    assert_eq!(decoded, raw.pixels);
}

#[cfg(unix)]
#[test]
fn atomic_write_keeps_private_0600_mode_under_umask_022() {
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new("sh")
        .args([
            "-c",
            "umask 022 && exec \"$1\" --exact subprocess_test_runner --nocapture",
            "--",
        ])
        .arg(&exe)
        .env("NSH_SC_TEST_CASE", "umask_022_private_mode")
        .output()
        .expect("run umask 022 private mode subprocess");
    assert!(
        output.status.success(),
        "umask_022_private_mode failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn local_directory_fd_lock_still_returns_etimedout_when_externally_held() {
    let allowed_dir = tempfile::tempdir().expect("local dir fd lock tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon local dir");

    // Hold ONLY the directory FD lock (not the /tmp shared lock) to verify local filesystems
    // still enforce the second-layer directory FD lock after the Linux NFS fstatfs check.
    let dir_fd = std::fs::File::open(&allowed_root).expect("open local dir");
    dir_fd.lock().expect("lock local dir fd");

    run_subprocess_case("local_dir_fd_lock_contended", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root);
    });

    drop(dir_fd);

    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_solid_rgba(8, 8, [60, 180, 120, 255]);
    let out_path = allowed_root.join("after_dir_fd_unlock.png");
    let written = encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
        .expect("write must succeed once local directory FD lock is released");
    assert_eq!(PathBuf::from(&written.path), out_path);
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn inject_png_text_chunk(png_bytes: &[u8], keyword: &str, text: &str) -> Vec<u8> {
    assert!(png_bytes.len() > 33 && png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let mut payload = Vec::with_capacity(keyword.len() + 1 + text.len());
    payload.extend_from_slice(keyword.as_bytes());
    payload.push(0);
    payload.extend_from_slice(text.as_bytes());

    let mut chunk = Vec::with_capacity(12 + payload.len());
    chunk.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    chunk.extend_from_slice(b"tEXt");
    chunk.extend_from_slice(&payload);
    let crc = png_crc32(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());

    // Insert right after the 8-byte PNG signature + 25-byte IHDR chunk.
    let mut out = Vec::with_capacity(png_bytes.len() + chunk.len());
    out.extend_from_slice(&png_bytes[..33]);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&png_bytes[33..]);
    out
}

#[test]
fn decode_to_rgba_probes_max_width_rgba16_png_with_text_chunk() {
    // 67,108,864 x 1 RGBA16 has a 512 MiB single scanline (exactly 256 MiB RGBA8 output).
    // With a non-empty `tEXt` chunk before IDAT, `into_dimensions()` exceeds the default 512 MiB
    // image probe budget unless the 576 MiB RGBA16 budget is applied before probing dimensions.
    let width = (MAX_FRAME_RGBA_BYTES / 4) as u32;
    let height = 1u32;
    assert_eq!(width, 67_108_864);

    let mut raw16 = vec![0u8; (width as usize) * 8];
    // First pixel: RGBA16 [0xFFFF, 0x0000, 0x8080, 0xFFFF] -> RGBA8 [255, 0, 128, 255].
    raw16[0..8].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00, 0x80, 0x80, 0xFF, 0xFF]);
    // Last pixel: RGBA16 [0x0000, 0xFFFF, 0x4040, 0xFFFF] -> RGBA8 [0, 255, 64, 255].
    let last_offset = raw16.len() - 8;
    raw16[last_offset..].copy_from_slice(&[0x00, 0x00, 0xFF, 0xFF, 0x40, 0x40, 0xFF, 0xFF]);

    let mut encoded_png = Vec::new();
    let encoder = PngEncoder::new_with_quality(
        &mut encoded_png,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::NoFilter,
    );
    encoder
        .write_image(&raw16, width, height, ExtendedColorType::Rgba16)
        .expect("encode 67108864x1 RGBA16 png");
    drop(raw16);

    let png_with_text = inject_png_text_chunk(&encoded_png, "Comment", "rgba16-probe-budget");
    drop(encoded_png);

    let frame = nsh_screen_capture::CaptureFrame {
        width,
        height,
        format: CaptureFormat::Png,
        bytes: png_with_text.clone(),
        timestamp_ms: 0.0,
    };
    let (dw, dh, decoded) = decode_to_rgba(&frame).expect("decode 67108864x1 RGBA16 png with tEXt chunk");
    assert_eq!((dw, dh), (width, height));
    assert_eq!(decoded.len(), MAX_FRAME_RGBA_BYTES);
    assert_eq!(&decoded[0..4], &[255, 0, 128, 255]);
    assert_eq!(&decoded[decoded.len() - 4..], &[0, 255, 64, 255]);
    drop(decoded);

    // Adjacent oversized dimension (67,108,865 x 1) must still fail with EINVAL.
    let oversized_frame = nsh_screen_capture::CaptureFrame {
        width: width + 1,
        height,
        format: CaptureFormat::Png,
        bytes: png_with_text,
        timestamp_ms: 0.0,
    };
    let err = decode_to_rgba(&oversized_frame).expect_err("67108865x1 exceeds 256 MiB output limit");
    assert_eq!(err.code(), "EINVAL");
}

#[cfg(unix)]
#[test]
fn unix_local_shared_lock_file_works_when_existing_lock_is_read_only() {
    struct CleanupGuard(PathBuf);
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let allowed_dir = tempfile::tempdir().expect("ro lock tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon ro lock dir");
    let meta = std::fs::metadata(&allowed_root).expect("metadata allowed_root");
    let shared_tmp = std::path::Path::new("/tmp");
    let lock_dir = if shared_tmp.is_dir() {
        shared_tmp.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    let lock_path =
        lock_dir.join(format!("nsh-screen-capture-dir-{:016x}-{:016x}.lock", meta.dev(), meta.ino()));
    std::fs::write(&lock_path, b"").expect("seed existing local lock file");
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o444))
        .expect("chmod local lock file 0444");
    let _guard = CleanupGuard(lock_path);

    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_solid_rgba(8, 8, [15, 210, 90, 255]);
    let out_path = allowed_root.join("ro_lock_ok.png");
    let written = encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
        .expect("local filesystem lock must open read-only lock file with O_RDONLY and succeed");
    assert_eq!(PathBuf::from(&written.path), out_path);
}

#[cfg(unix)]
#[test]
fn unauthorized_dangling_symlink_fails_fast_without_locking_or_creating_lock_file() {
    struct CleanupGuard(PathBuf);
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let allowed_dir = tempfile::tempdir().expect("allowed dir for dangling symlink test");
    let outside_dir = tempfile::tempdir().expect("outside dir for dangling symlink test");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let outside_root = access_canonicalize(outside_dir.path()).expect("canon outside");

    let dangling = outside_root.join("dangling.png");
    std::os::unix::fs::symlink(outside_root.join("missing_target.png"), &dangling)
        .expect("create dangling symlink in unauthorized dir");

    let outside_meta = std::fs::metadata(&outside_root).expect("metadata outside_root");
    let shared_tmp = std::path::Path::new("/tmp");
    let lock_dir = if shared_tmp.is_dir() {
        shared_tmp.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    let outside_lock_path = lock_dir.join(format!(
        "nsh-screen-capture-dir-{:016x}-{:016x}.lock",
        outside_meta.dev(),
        outside_meta.ino()
    ));
    let _ = std::fs::remove_file(&outside_lock_path);
    let _guard = CleanupGuard(outside_lock_path.clone());

    // Hold an exclusive flock on the unauthorized directory FD itself (without touching the
    // shared lock file path) so any unauthorized retry lock attempt would either create the
    // shared lock file or block for 5s and return ETIMEDOUT.
    let outside_fd = std::fs::File::open(&outside_root).expect("open outside_root");
    outside_fd.lock().expect("lock outside_root fd");

    run_subprocess_case("unauthorized_dangling_symlink_no_lock", Duration::from_secs(5), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", &dangling);
    });

    assert!(
        !outside_lock_path.exists(),
        "unauthorized directory must never have a shared lock file created at {}",
        outside_lock_path.display()
    );
    drop(outside_fd);
}

#[cfg(windows)]
#[test]
fn windows_lock_dir_falls_back_when_programdata_empty_or_unwritable() {
    struct RestoreAclGuard(PathBuf);
    impl Drop for RestoreAclGuard {
        fn drop(&mut self) {
            let _ = Command::new("icacls")
                .arg(&self.0)
                .args(["/remove:d", "*S-1-1-0"])
                .status();
        }
    }

    let allowed_dir = tempfile::tempdir().expect("win lock fallback allowed");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");

    // 1. Empty ProgramData & SystemRoot fall back to TEMP.
    let empty_temp = tempfile::tempdir().expect("empty env fallback temp");
    run_subprocess_case("windows_lock_dir_fallback_writer", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", allowed_root.join("empty_env.png"))
            .env("ProgramData", "")
            .env("SystemRoot", "")
            .env("TEMP", empty_temp.path())
            .env("TMP", empty_temp.path());
    });
    assert!(
        std::fs::read_dir(empty_temp.path())
            .expect("read empty_temp")
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".lock")),
        "lock file must be created in TEMP when ProgramData and SystemRoot are empty"
    );

    // 2. Existing but non-writable ProgramData lock subdir falls back to TEMP.
    let ro_pd = tempfile::tempdir().expect("ro programdata tempdir");
    let ro_lock_subdir = ro_pd.path().join("nsh-screen-capture-locks");
    std::fs::create_dir_all(&ro_lock_subdir).expect("create ro lock subdir");
    let acl_status = Command::new("icacls")
        .arg(&ro_lock_subdir)
        .args(["/deny", "*S-1-1-0:(W)"])
        .status()
        .expect("deny write on ro lock subdir");
    assert!(acl_status.success(), "icacls /deny must succeed");
    let _acl_guard = RestoreAclGuard(ro_lock_subdir.clone());

    let fallback_temp = tempfile::tempdir().expect("ro fallback temp");
    run_subprocess_case("windows_lock_dir_fallback_writer", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", allowed_root.join("ro_pd.png"))
            .env("ProgramData", ro_pd.path())
            .env("SystemRoot", "")
            .env("TEMP", fallback_temp.path())
            .env("TMP", fallback_temp.path());
    });
    assert!(
        std::fs::read_dir(fallback_temp.path())
            .expect("read fallback_temp")
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".lock")),
        "lock file must fall back to TEMP when ProgramData lock subdir is not writable"
    );

    // 3. Control: writable ProgramData is still preferred over TEMP.
    let writable_pd = tempfile::tempdir().expect("writable programdata tempdir");
    let control_temp = tempfile::tempdir().expect("control temp");
    run_subprocess_case("windows_lock_dir_fallback_writer", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", allowed_root.join("writable_pd.png"))
            .env("ProgramData", writable_pd.path())
            .env("SystemRoot", "")
            .env("TEMP", control_temp.path())
            .env("TMP", control_temp.path());
    });
    let pd_locks = writable_pd.path().join("nsh-screen-capture-locks");
    assert!(
        std::fs::read_dir(&pd_locks)
            .expect("read writable_pd lock dir")
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".lock")),
        "writable ProgramData lock dir must be preferred over TEMP"
    );
    assert!(
        !std::fs::read_dir(control_temp.path())
            .expect("read control_temp")
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".lock")),
        "TEMP must not receive lock file when ProgramData is writable"
    );
}

#[cfg(windows)]
#[test]
fn windows_lock_path_directory_and_junction_rejected_without_fallback() {
    let allowed_dir = tempfile::tempdir().expect("win lock non-file allowed");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let pd_dir = tempfile::tempdir().expect("win lock non-file programdata");
    let fallback_temp = tempfile::tempdir().expect("win lock non-file fallback temp");
    let junction_target = tempfile::tempdir().expect("win lock junction target");

    // 1. Discover the exact lock filename under `ProgramData\nsh-screen-capture-locks`.
    run_subprocess_case("windows_lock_dir_fallback_writer", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", allowed_root.join("probe.png"))
            .env("ProgramData", pd_dir.path())
            .env("SystemRoot", "")
            .env("TEMP", fallback_temp.path())
            .env("TMP", fallback_temp.path());
    });
    let pd_locks = pd_dir.path().join("nsh-screen-capture-locks");
    let lock_path = std::fs::read_dir(&pd_locks)
        .expect("read pd_locks")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".lock"))
        })
        .expect("probe write must create lock file under ProgramData");
    std::fs::remove_file(&lock_path).expect("remove probed lock file");

    let has_fallback_lock = || {
        std::fs::read_dir(fallback_temp.path())
            .expect("read fallback_temp")
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".lock"))
    };

    // 2. Plain directory at `lock_path` must fail with EINVAL without falling back to TEMP.
    std::fs::create_dir(&lock_path).expect("place directory at lock_path");
    run_subprocess_case("windows_lock_path_expect_einval", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", allowed_root.join("dir_blocked.png"))
            .env("ProgramData", pd_dir.path())
            .env("SystemRoot", "")
            .env("TEMP", fallback_temp.path())
            .env("TMP", fallback_temp.path());
    });
    assert!(
        !has_fallback_lock(),
        "directory at lock_path must not trigger fallback lock creation in TEMP"
    );
    std::fs::remove_dir(&lock_path).expect("remove directory at lock_path");

    // 3. NTFS directory junction at `lock_path` must fail with EINVAL without falling back to TEMP.
    let mklink_status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&lock_path)
        .arg(junction_target.path())
        .status()
        .expect("create NTFS junction at lock_path");
    assert!(mklink_status.success(), "mklink /J at lock_path must succeed");
    run_subprocess_case("windows_lock_path_expect_einval", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", allowed_root.join("junction_blocked.png"))
            .env("ProgramData", pd_dir.path())
            .env("SystemRoot", "")
            .env("TEMP", fallback_temp.path())
            .env("TMP", fallback_temp.path());
    });
    assert!(
        !has_fallback_lock(),
        "NTFS junction at lock_path must not trigger fallback lock creation in TEMP"
    );
    std::fs::remove_dir(&lock_path).expect("remove NTFS junction at lock_path");

    // 4. Control: once removed, normal write succeeds and recreates regular lock file in ProgramData.
    run_subprocess_case("windows_lock_dir_fallback_writer", Duration::from_secs(15), |cmd| {
        cmd.env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", allowed_root.join("after_cleanup.png"))
            .env("ProgramData", pd_dir.path())
            .env("SystemRoot", "")
            .env("TEMP", fallback_temp.path())
            .env("TMP", fallback_temp.path());
    });
    assert!(lock_path.is_file(), "regular lock file must be recreated in ProgramData");
    assert!(!has_fallback_lock(), "TEMP must remain clean after control write");
}

#[test]
fn timeout_error_maps_to_etimedout_distinct_from_unavailable_and_cancelled() {
    let timeout_err = CaptureError::Io {
        message: "portal response timed out".to_owned(),
        code: codes::TIMED_OUT,
    };
    assert_eq!(timeout_err.code(), "ETIMEDOUT");
    let js_timeout = nsh_core::element::JsError::from(timeout_err);
    assert_eq!(js_timeout.code(), Some("ETIMEDOUT"));

    let unavailable_err = CaptureError::Unavailable("portal absent".to_owned());
    assert_eq!(unavailable_err.code(), codes::UNAVAILABLE);
    let cancelled_err = CaptureError::Cancelled("user cancelled".to_owned());
    assert_eq!(cancelled_err.code(), "ECANCELED");
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn encode_and_write_frame_rejects_non_utf8_canonical_path_before_writing() {
    let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_checkerboard_rgba(16, 12);

    let non_utf8_dir = allowed_root.join(OsString::from_vec(b"non_utf8_\xff_dir".to_vec()));
    std::fs::create_dir(&non_utf8_dir).expect("create non-utf8 dir");
    let link_to_non_utf8 = allowed_root.join("utf8_link_to_non_utf8");
    std::os::unix::fs::symlink(&non_utf8_dir, &link_to_non_utf8).expect("create symlink to non-utf8 dir");

    let target_via_link = link_to_non_utf8.join("shot.png");
    let err =
        encode_and_write_frame(&raw, None, CaptureFormat::Png, &target_via_link.to_string_lossy(), &sys)
            .expect_err("non-UTF-8 canonical target must be rejected with EINVAL");
    assert_eq!(err.code(), "EINVAL");
    assert!(
        !non_utf8_dir.join("shot.png").exists(),
        "file must not be written when canonical path is non-UTF-8"
    );

    // Control: normal UTF-8 directory symlink inside the same allowed root succeeds.
    let utf8_dir = allowed_root.join("utf8_real_dir");
    std::fs::create_dir(&utf8_dir).expect("create utf8 dir");
    let link_to_utf8 = allowed_root.join("utf8_link_ok");
    std::os::unix::fs::symlink(&utf8_dir, &link_to_utf8).expect("create symlink to utf8 dir");

    let ok_via_link = link_to_utf8.join("shot.png");
    let written =
        encode_and_write_frame(&raw, None, CaptureFormat::Png, &ok_via_link.to_string_lossy(), &sys)
            .expect("UTF-8 canonical symlink write must succeed");
    let written_bytes = std::fs::read(&written.path).expect("returned canonical path must be readable");
    assert!(written_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_portal_source_resolution_handles_window_monitor_and_conflicts() {
    use nsh_screen_capture::ResolvedCaptureOptions;
    use nsh_screen_capture::portal::{
        PORTAL_MONITOR_SOURCE_ID, PORTAL_WINDOW_SOURCE_ID, resolve_portal_source_types,
    };

    assert_eq!(resolve_portal_source_types(None, None).expect("default"), 1);
    assert_eq!(
        resolve_portal_source_types(None, Some(CaptureSourceKind::Display)).expect("display"),
        1
    );
    assert_eq!(
        resolve_portal_source_types(None, Some(CaptureSourceKind::Region)).expect("region"),
        1
    );
    assert_eq!(
        resolve_portal_source_types(None, Some(CaptureSourceKind::Window)).expect("window"),
        2
    );

    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_MONITOR_SOURCE_ID), None).expect("monitor id"),
        1
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_MONITOR_SOURCE_ID), Some(CaptureSourceKind::Display))
            .expect("monitor id + display"),
        1
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_MONITOR_SOURCE_ID), Some(CaptureSourceKind::Region))
            .expect("monitor id + region"),
        1
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_MONITOR_SOURCE_ID), Some(CaptureSourceKind::Window))
            .expect_err("monitor id + window conflict")
            .code(),
        "EINVAL"
    );

    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_WINDOW_SOURCE_ID), None).expect("window id"),
        2
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_WINDOW_SOURCE_ID), Some(CaptureSourceKind::Window))
            .expect("window id + window"),
        2
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_WINDOW_SOURCE_ID), Some(CaptureSourceKind::Display))
            .expect_err("window id + display conflict")
            .code(),
        "EINVAL"
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_WINDOW_SOURCE_ID), Some(CaptureSourceKind::Region))
            .expect_err("window id + region conflict")
            .code(),
        "EINVAL"
    );
    assert_eq!(
        resolve_portal_source_types(Some("portal:unknown"), None)
            .expect_err("unknown id")
            .code(),
        "EINVAL"
    );
    assert_eq!(
        resolve_portal_source_types(Some(""), None)
            .expect_err("empty id")
            .code(),
        "EINVAL"
    );

    // Ensure ResolvedCaptureOptions preserves omitted vs explicit `kind`.
    let omitted = ResolvedCaptureOptions::from_options(Some(CaptureOptions {
        source_id: Some(PORTAL_WINDOW_SOURCE_ID.to_owned()),
        ..Default::default()
    }));
    assert_eq!(omitted.kind, None);
    let explicit = ResolvedCaptureOptions::from_options(Some(CaptureOptions {
        source_id: Some(PORTAL_WINDOW_SOURCE_ID.to_owned()),
        kind: Some(CaptureSourceKind::Display),
        ..Default::default()
    }));
    assert_eq!(explicit.kind, Some(CaptureSourceKind::Display));
}

#[cfg(target_os = "linux")]
#[test]
fn probe_screencast_portal_succeeds_inside_active_tokio_runtime() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let probe = rt.block_on(async { nsh_screen_capture::portal::probe_screencast_portal() });
    let _ = probe.available;
}

fn run_subprocess_case(case: &str, timeout: Duration, configure: impl FnOnce(&mut Command)) {
    let exe = std::env::current_exe().expect("locate current test executable");
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "subprocess_test_runner", "--nocapture"])
        .env("NSH_SC_TEST_CASE", case)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure(&mut cmd);

    let mut child = cmd.spawn().expect("spawn isolated test subprocess");
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("poll test subprocess") {
            Some(_) => break,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let output = child
                    .wait_with_output()
                    .expect("collect killed subprocess output");
                panic!(
                    "subprocess case `{case}` timed out after {timeout:?}\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            },
            None => thread::sleep(Duration::from_millis(20)),
        }
    }

    let output = child.wait_with_output().expect("collect subprocess output");
    assert!(
        output.status.success(),
        "subprocess case `{case}` failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn atomic_write_preserves_preexisting_temp_file_and_retries() {
    run_subprocess_case("temp_collision_retry", Duration::from_secs(15), |_| {});
}

#[test]
fn atomic_write_preserves_preexisting_temp_files_when_retries_exhausted() {
    run_subprocess_case("temp_collision_exhausted", Duration::from_secs(15), |_| {});
}

#[test]
fn atomic_write_supports_long_output_filename() {
    let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let raw = make_checkerboard_rgba(16, 12);

    // 240-byte filename would exceed the 255-byte filesystem component limit if embedded in the temp name.
    let long_name = format!("{}.png", "a".repeat(236));
    let out_path = allowed_root.join(&long_name);
    let written = encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
        .expect("long filename write must succeed");
    assert_eq!((written.width, written.height), (16, 12));
    let bytes = std::fs::read(&written.path).expect("read written long-name png");
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[test]
fn set_backend_drops_previous_backend_outside_write_lock() {
    run_subprocess_case("backend_drop_reentrancy", Duration::from_secs(10), |_| {});
}

#[test]
fn available_tracks_registered_backend_state() {
    run_subprocess_case("available_backend_lifecycle", Duration::from_secs(10), |_| {});
}

#[test]
fn atomic_write_skips_temp_candidate_matching_target_filename() {
    run_subprocess_case("target_matches_first_temp_candidate", Duration::from_secs(15), |_| {});
    run_subprocess_case("target_matches_temp_exhausted", Duration::from_secs(15), |_| {});
    run_subprocess_case("target_matches_case_variant_temp_retry", Duration::from_secs(15), |_| {});
    run_subprocess_case("target_matches_case_variant_temp_exhausted", Duration::from_secs(15), |_| {});
}

#[test]
fn concurrent_atomic_write_targeting_sibling_temp_name_preserves_both_frames() {
    run_subprocess_case("concurrent_temp_name_race", Duration::from_secs(15), |_| {});
}

#[test]
fn cross_process_concurrent_atomic_write_preserves_both_frames() {
    let allowed_dir = tempfile::tempdir().expect("shared cross-process tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon shared dir");
    let tmpdir_a = tempfile::tempdir().expect("isolated tmpdir A");
    let tmpdir_b = tempfile::tempdir().expect("isolated tmpdir B");
    let exe = std::env::current_exe().expect("current test executable");

    let spawn_writer = |case: &str, out_path: &PathBuf, tmpdir: &std::path::Path| {
        Command::new(&exe)
            .args(["--exact", "subprocess_test_runner", "--nocapture"])
            .env("NSH_SC_TEST_CASE", case)
            .env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", out_path)
            .env("TMPDIR", tmpdir)
            .env("TEMP", tmpdir)
            .env("TMP", tmpdir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn cross-process writer")
    };

    let wait_child = |mut child: std::process::Child, label: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match child.try_wait().expect("poll cross-process child") {
                Some(_) => break,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let out = child.wait_with_output().expect("collect killed child");
                    panic!(
                        "cross-process writer `{label}` timed out\nstdout:\n{}\nstderr:\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr),
                    );
                },
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
        let out = child.wait_with_output().expect("collect child output");
        assert!(
            out.status.success(),
            "cross-process writer `{label}` failed with {}\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    };

    // Process A writes a large red image to `proc_a.png` with `tmpdir_a`. Process B uses a
    // distinct `tmpdir_b` and targets Process A's exact temp filename `.nsh-capture.tmp.{pid_a}.1`.
    let path_a = allowed_root.join("proc_a.png");
    let child_a = spawn_writer("cross_process_writer_a", &path_a, tmpdir_a.path());
    let pid_a = child_a.id();
    let path_b = allowed_root.join(format!(".nsh-capture.tmp.{pid_a}.1"));

    // Wait briefly until Process A creates its temp file (or finishes) so Process B contends
    // directly with Process A's in-flight atomic write.
    let observe_deadline = Instant::now() + Duration::from_secs(5);
    while !path_b.exists() && !path_a.exists() && Instant::now() < observe_deadline {
        thread::sleep(Duration::from_millis(1));
    }

    let child_b = spawn_writer("cross_process_writer_b", &path_b, tmpdir_b.path());
    wait_child(child_a, "writer_a");
    wait_child(child_b, "writer_b");

    let bytes_a = std::fs::read(&path_a).expect("Process A output must exist");
    let bytes_b = std::fs::read(&path_b).expect("Process B output must exist");
    let (_, _, decoded_a) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 256,
        height: 256,
        format: CaptureFormat::Png,
        bytes: bytes_a,
        timestamp_ms: 0.0,
    })
    .expect("decode Process A png");
    let (_, _, decoded_b) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 32,
        height: 32,
        format: CaptureFormat::Png,
        bytes: bytes_b,
        timestamp_ms: 0.0,
    })
    .expect("decode Process B png");
    assert_eq!(decoded_a, make_solid_rgba(256, 256, [230, 20, 20, 255]).pixels);
    assert_eq!(decoded_b, make_solid_rgba(32, 32, [20, 20, 230, 255]).pixels);

    // Verify no stray `.lock` file was placed in the user's output directory.
    let entries: Vec<_> = std::fs::read_dir(&allowed_root)
        .expect("read output dir")
        .map(|e| e.expect("dir entry").file_name())
        .collect();
    assert_eq!(
        entries.len(),
        2,
        "output directory must contain only the two target PNGs, found: {entries:?}"
    );
}

#[cfg(unix)]
struct ChmodRestoreGuard {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl Drop for ChmodRestoreGuard {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

#[cfg(unix)]
#[test]
fn locked_dir_times_out_without_blocking_unrelated_dir() {
    let dir_a = tempfile::tempdir().expect("dir_a");
    let dir_b = tempfile::tempdir().expect("dir_b");
    let root_a = access_canonicalize(dir_a.path()).expect("canon dir_a");
    let root_b = access_canonicalize(dir_b.path()).expect("canon dir_b");

    // Hold an external exclusive lock on dir_a.
    let external_lock = std::fs::File::open(&root_a).expect("open dir_a");
    external_lock.lock().expect("lock dir_a externally");

    let root_a_str = root_a.to_string_lossy().into_owned();
    let out_a = root_a.join("blocked.png");
    let out_a_str = out_a.to_string_lossy().into_owned();
    let handle_a = thread::spawn(move || {
        let sys_a = make_write_system(vec![root_a_str]);
        let red = make_solid_rgba(16, 12, [220, 10, 10, 255]);
        encode_and_write_frame(&red, None, CaptureFormat::Png, &out_a_str, &sys_a)
    });

    // Give thread A time to enter the lock wait on dir_a, then confirm dir_b is completely unblocked.
    thread::sleep(Duration::from_millis(100));
    let start_b = Instant::now();
    let sys_b = make_write_system(vec![root_b.to_string_lossy().into_owned()]);
    let blue = make_solid_rgba(16, 12, [10, 10, 220, 255]);
    let out_b = root_b.join("unrelated.png");
    encode_and_write_frame(&blue, None, CaptureFormat::Png, &out_b.to_string_lossy(), &sys_b)
        .expect("write to unrelated dir_b must not be blocked by dir_a lock");
    assert!(
        start_b.elapsed() < Duration::from_secs(2),
        "dir_b write unexpectedly waited on dir_a: {:?}",
        start_b.elapsed()
    );

    // Thread A must fail with ETIMEDOUT rather than deadlocking indefinitely.
    let err_a = handle_a
        .join()
        .expect("thread A panicked")
        .expect_err("write to externally locked dir_a must time out");
    assert_eq!(err_a.code(), "ETIMEDOUT");
    assert!(!out_a.exists());

    // Releasing the external lock allows subsequent writes to dir_a to succeed immediately.
    drop(external_lock);
    let sys_a = make_write_system(vec![root_a.to_string_lossy().into_owned()]);
    let green = make_solid_rgba(16, 12, [10, 200, 10, 255]);
    let after_unlock = root_a.join("after_unlock.png");
    encode_and_write_frame(&green, None, CaptureFormat::Png, &after_unlock.to_string_lossy(), &sys_a)
        .expect("write to dir_a must succeed after releasing external lock");
    assert!(after_unlock.is_file());
}

#[cfg(unix)]
#[test]
fn atomic_write_succeeds_in_write_only_0300_directory() {
    let dir = tempfile::tempdir().expect("0300 tempdir");
    let root = access_canonicalize(dir.path()).expect("canon 0300 dir");
    let _restore = ChmodRestoreGuard {
        path: root.clone(),
        mode: 0o700,
    };

    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o300)).expect("chmod 0300");

    let sys = make_write_system(vec![root.to_string_lossy().into_owned()]);
    let red = make_solid_rgba(16, 12, [230, 25, 25, 255]);
    let blue = make_solid_rgba(16, 12, [25, 25, 230, 255]);
    let target = root.join("shot.png");

    // Both initial creation and overwrite must succeed in a write+search (`0300`) directory.
    encode_and_write_frame(&red, None, CaptureFormat::Png, &target.to_string_lossy(), &sys)
        .expect("initial write in 0300 dir must succeed");
    encode_and_write_frame(&blue, None, CaptureFormat::Png, &target.to_string_lossy(), &sys)
        .expect("overwrite in 0300 dir must succeed");

    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).expect("restore 0700");
    let bytes = std::fs::read(&target).expect("read png after restoring permissions");
    let (_, _, decoded) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 16,
        height: 12,
        format: CaptureFormat::Png,
        bytes,
        timestamp_ms: 0.0,
    })
    .expect("decode png from 0300 dir");
    assert_eq!(decoded, blue.pixels);
}

#[test]
fn capture_to_file_succeeds_in_cross_process_temp_name_race() {
    let allowed_dir = tempfile::tempdir().expect("shared ctf tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon shared ctf dir");
    let tmpdir_a = tempfile::tempdir().expect("ctf tmpdir A");
    let tmpdir_b = tempfile::tempdir().expect("ctf tmpdir B");
    let exe = std::env::current_exe().expect("current test executable");

    let spawn_writer = |case: &str, out_path: &PathBuf, tmpdir: &std::path::Path| {
        Command::new(&exe)
            .args(["--exact", "subprocess_test_runner", "--nocapture"])
            .env("NSH_SC_TEST_CASE", case)
            .env("NSH_SC_SHARED_ROOT", &allowed_root)
            .env("NSH_SC_OUT_PATH", out_path)
            .env("TMPDIR", tmpdir)
            .env("TEMP", tmpdir)
            .env("TMP", tmpdir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ctf cross-process writer")
    };

    let path_a = allowed_root.join("proc_a_ctf.png");
    let mut child_a = spawn_writer("cross_process_writer_a", &path_a, tmpdir_a.path());
    let pid_a = child_a.id();
    let path_b = allowed_root.join(format!(".nsh-capture.tmp.{pid_a}.1"));

    let observe_deadline = Instant::now() + Duration::from_secs(5);
    while !path_b.exists() && !path_a.exists() && Instant::now() < observe_deadline {
        thread::sleep(Duration::from_millis(1));
    }

    let mut child_b = spawn_writer("cross_process_capture_to_file_b", &path_b, tmpdir_b.path());
    let deadline = Instant::now() + Duration::from_secs(20);
    for (label, child) in [("writer_a", &mut child_a), ("capture_to_file_b", &mut child_b)] {
        loop {
            match child.try_wait().expect("poll ctf child") {
                Some(_) => break,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    panic!("cross-process `{label}` timed out");
                },
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
    }
    let out_a = child_a.wait_with_output().expect("collect writer_a");
    let out_b = child_b.wait_with_output().expect("collect capture_to_file_b");
    assert!(
        out_a.status.success(),
        "writer_a failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        out_b.status.success(),
        "capture_to_file_b failed: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    let (_, _, decoded_a) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 256,
        height: 256,
        format: CaptureFormat::Png,
        bytes: std::fs::read(&path_a).expect("read proc_a_ctf.png"),
        timestamp_ms: 0.0,
    })
    .expect("decode proc_a_ctf.png");
    let (_, _, decoded_b) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 8,
        height: 6,
        format: CaptureFormat::Png,
        bytes: std::fs::read(&path_b).expect("read capture_to_file_b output"),
        timestamp_ms: 0.0,
    })
    .expect("decode capture_to_file_b output");
    assert_eq!(decoded_a, make_solid_rgba(256, 256, [230, 20, 20, 255]).pixels);
    assert_eq!(decoded_b, make_checkerboard_rgba(8, 6).pixels);
}

#[cfg(target_os = "linux")]
#[test]
fn portal_probe_times_out_on_stalled_session_bus() {
    let sock_dir = tempfile::tempdir().expect("stalled bus tempdir");
    let sock_path = sock_dir.path().join("stalled_session.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind stalled bus socket");

    // Accept the incoming D-Bus connection and intentionally hold it open without replying.
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            let _ = done_rx.recv_timeout(Duration::from_secs(15));
        }
    });

    let address = format!("unix:path={}", sock_path.display());
    run_subprocess_case("portal_stalled_bus_timeout", Duration::from_secs(15), |cmd| {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", &address);
    });

    let _ = done_tx.send(());
    let _ = server.join();
}

fn make_solid_rgba(width: u32, height: u32, rgba: [u8; 4]) -> RawRgbaFrame {
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for _ in 0..(width as usize * height as usize) {
        pixels.extend_from_slice(&rgba);
    }
    RawRgbaFrame {
        width,
        height,
        pixels,
        timestamp_ms: 1_700_000_000_000.0,
    }
}

#[test]
fn encode_and_write_frame_overwrites_existing_target_atomically() {
    let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
    let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
    let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
    let red = make_solid_rgba(16, 12, [220, 20, 30, 255]);
    let blue = make_solid_rgba(16, 12, [15, 45, 235, 255]);

    let out_path = allowed_root.join("repeated_overwrite.png");
    let first = encode_and_write_frame(&red, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
        .expect("initial write must succeed");
    assert_eq!(PathBuf::from(&first.path), out_path);
    let first_bytes = std::fs::read(&out_path).expect("read first png");
    let (_, _, first_rgba) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 16,
        height: 12,
        format: CaptureFormat::Png,
        bytes: first_bytes,
        timestamp_ms: 0.0,
    })
    .expect("decode first png");
    assert_eq!(first_rgba, red.pixels);

    let second = encode_and_write_frame(&blue, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
        .expect("overwrite must succeed");
    assert_eq!(PathBuf::from(&second.path), out_path);
    let second_bytes = std::fs::read(&out_path).expect("read overwritten png");
    let (_, _, second_rgba) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
        width: 16,
        height: 12,
        format: CaptureFormat::Png,
        bytes: second_bytes,
        timestamp_ms: 0.0,
    })
    .expect("decode overwritten png");
    assert_eq!(second_rgba, blue.pixels);
}

#[cfg(target_os = "linux")]
#[test]
fn portal_probe_without_dbus_env_uses_xdg_runtime_fallback() {
    let empty_runtime_dir = tempfile::tempdir().expect("empty xdg runtime dir");
    run_subprocess_case("portal_missing_bus", Duration::from_secs(15), |cmd| {
        cmd.env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("XDG_RUNTIME_DIR", empty_runtime_dir.path());
    });
    run_subprocess_case("portal_sync_async_parity", Duration::from_secs(15), |cmd| {
        cmd.env_remove("DBUS_SESSION_BUS_ADDRESS");
    });
}

struct WorkerCleanupBackend {
    stop_tx: Mutex<Option<mpsc::Sender<()>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    worker_observed_none: Arc<AtomicBool>,
    drop_observed_none: Arc<AtomicBool>,
}

impl WorkerCleanupBackend {
    fn new(worker_observed_none: Arc<AtomicBool>, drop_observed_none: Arc<AtomicBool>) -> Self {
        let (stop_tx, stop_rx) = mpsc::channel();
        let observed = worker_observed_none.clone();
        let worker = thread::spawn(move || {
            let _ = stop_rx.recv();
            if backend().is_none() {
                observed.store(true, Ordering::SeqCst);
            }
        });
        Self {
            stop_tx: Mutex::new(Some(stop_tx)),
            worker: Mutex::new(Some(worker)),
            worker_observed_none,
            drop_observed_none,
        }
    }
}

impl ScreenCaptureBackend for WorkerCleanupBackend {
    fn available(&self) -> bool {
        true
    }

    fn permission_status(&self) -> nsh_screen_capture::CapturePermissionStatus {
        nsh_screen_capture::CapturePermissionStatus::Granted
    }

    fn list_sources(&self) -> Result<Vec<CaptureSource>, CaptureError> {
        Ok(Vec::new())
    }

    fn capture_raw(
        &self,
        _source_id: Option<&str>,
        _kind: Option<CaptureSourceKind>,
        _include_cursor: bool,
    ) -> Result<RawRgbaFrame, CaptureError> {
        Err(CaptureError::Unavailable("not used in drop test".to_owned()))
    }
}

struct CountingCaptureBackend {
    calls: Arc<AtomicUsize>,
}

impl ScreenCaptureBackend for CountingCaptureBackend {
    fn available(&self) -> bool {
        true
    }

    fn permission_status(&self) -> nsh_screen_capture::CapturePermissionStatus {
        nsh_screen_capture::CapturePermissionStatus::Granted
    }

    fn list_sources(&self) -> Result<Vec<CaptureSource>, CaptureError> {
        Ok(Vec::new())
    }

    fn capture_raw(
        &self,
        _source_id: Option<&str>,
        _kind: Option<CaptureSourceKind>,
        _include_cursor: bool,
    ) -> Result<RawRgbaFrame, CaptureError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(make_checkerboard_rgba(8, 6))
    }
}

struct ConfigurableAvailabilityBackend {
    available: bool,
}

impl ScreenCaptureBackend for ConfigurableAvailabilityBackend {
    fn available(&self) -> bool {
        self.available
    }

    fn permission_status(&self) -> nsh_screen_capture::CapturePermissionStatus {
        if self.available {
            nsh_screen_capture::CapturePermissionStatus::Granted
        } else {
            nsh_screen_capture::CapturePermissionStatus::Unavailable
        }
    }

    fn list_sources(&self) -> Result<Vec<CaptureSource>, CaptureError> {
        Ok(Vec::new())
    }

    fn capture_raw(
        &self,
        _source_id: Option<&str>,
        _kind: Option<CaptureSourceKind>,
        _include_cursor: bool,
    ) -> Result<RawRgbaFrame, CaptureError> {
        Ok(make_checkerboard_rgba(8, 6))
    }
}

impl Drop for WorkerCleanupBackend {
    fn drop(&mut self) {
        if backend().is_none() {
            self.drop_observed_none.store(true, Ordering::SeqCst);
        }
        if let Some(tx) = self.stop_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle
                .join()
                .expect("backend worker thread must exit without deadlock");
        }
        assert!(self.worker_observed_none.load(Ordering::SeqCst));
    }
}

#[test]
fn subprocess_test_runner() {
    let Ok(case) = std::env::var("NSH_SC_TEST_CASE") else {
        return;
    };

    match case.as_str() {
        "temp_collision_retry" => {
            let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
            let raw = make_checkerboard_rgba(16, 12);

            let pid = std::process::id();
            let preexisting_tmp = allowed_root.join(format!(".nsh-capture.tmp.{pid}.1"));
            let sentinel = b"preserved-interrupted-capture";
            std::fs::write(&preexisting_tmp, sentinel).expect("seed preexisting temp file");

            let out_path = allowed_root.join("shot.png");
            let written =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
                    .expect("atomic write should retry past colliding temp filename");
            assert_eq!((written.width, written.height), (16, 12));
            assert_eq!(
                std::fs::read(&preexisting_tmp).expect("preexisting temp file must remain intact"),
                sentinel
            );
            assert!(
                !allowed_root.join(format!(".nsh-capture.tmp.{pid}.2")).exists(),
                "retry temp file must be renamed to target path"
            );
            let out_bytes = std::fs::read(&out_path).expect("read written target");
            assert!(out_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        },
        "temp_collision_exhausted" => {
            let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
            let raw = make_checkerboard_rgba(16, 12);

            let pid = std::process::id();
            for seq in 1..=64u64 {
                let path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.{seq}"));
                std::fs::write(&path, format!("preexisting-{seq}")).expect("seed colliding temp file");
            }

            let out_path = allowed_root.join("shot.png");
            let err =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
                    .expect_err("exhausted temp retries must return AlreadyExists");
            assert_eq!(err.code(), "EEXIST");
            assert!(!out_path.exists());

            for seq in 1..=64u64 {
                let path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.{seq}"));
                let content = std::fs::read_to_string(&path).expect("preexisting temp file must survive");
                assert_eq!(content, format!("preexisting-{seq}"));
            }
        },
        "backend_drop_reentrancy" => {
            let worker_observed_none = Arc::new(AtomicBool::new(false));
            let drop_observed_none = Arc::new(AtomicBool::new(false));

            set_backend(Some(Arc::new(WorkerCleanupBackend::new(
                worker_observed_none.clone(),
                drop_observed_none.clone(),
            ))));
            assert!(backend().is_some());

            set_backend(None);
            assert!(drop_observed_none.load(Ordering::SeqCst));
            assert!(worker_observed_none.load(Ordering::SeqCst));
            assert!(backend().is_none());
        },
        "available_backend_lifecycle" => {
            assert!(!ScreenCapture::available());
            assert!(!is_capture_available());

            set_backend(Some(Arc::new(ConfigurableAvailabilityBackend { available: true })));
            assert!(ScreenCapture::available());
            assert!(is_capture_available());
            let frame = ScreenCapture::capture_once(
                Some(CaptureOptions {
                    format: Some(CaptureFormat::Png),
                    ..Default::default()
                }),
                make_write_system(Vec::new()),
            )
            .expect("capture_once succeeds when backend is available");
            assert_eq!((frame.width, frame.height), (8, 6));

            set_backend(Some(Arc::new(ConfigurableAvailabilityBackend { available: false })));
            assert!(!ScreenCapture::available());
            assert!(!is_capture_available());

            set_backend(None);
            assert!(!ScreenCapture::available());
            assert!(!is_capture_available());
        },
        "target_matches_first_temp_candidate" => {
            let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
            let raw = make_checkerboard_rgba(16, 12);

            let pid = std::process::id();
            let target_path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.1"));
            let second_slot = allowed_root.join(format!(".nsh-capture.tmp.{pid}.2"));
            let sentinel = b"second-slot-preserved";
            std::fs::write(&second_slot, sentinel).expect("seed second temp slot");

            let written =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &target_path.to_string_lossy(), &sys)
                    .expect("write targeting first temp candidate must skip to another temp file");
            assert_eq!(PathBuf::from(&written.path), target_path);
            assert_eq!(
                std::fs::read(&second_slot).expect("second slot must remain untouched"),
                sentinel
            );
            assert!(
                !allowed_root.join(format!(".nsh-capture.tmp.{pid}.3")).exists(),
                "third slot temp file must be renamed onto target"
            );
            let out_bytes = std::fs::read(&target_path).expect("read target png");
            assert!(out_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        },
        "target_matches_temp_exhausted" => {
            let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
            let raw = make_checkerboard_rgba(16, 12);

            let pid = std::process::id();
            let target_path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.1"));
            for seq in 2..=64u64 {
                let path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.{seq}"));
                std::fs::write(&path, format!("preexisting-{seq}")).expect("seed temp slot");
            }

            let err =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &target_path.to_string_lossy(), &sys)
                    .expect_err("exhausted slots after skipping target must fail with EEXIST");
            assert_eq!(err.code(), "EEXIST");
            assert!(
                !target_path.exists(),
                "target path must never be opened or created directly as its own temp file"
            );
            for seq in 2..=64u64 {
                let path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.{seq}"));
                assert_eq!(
                    std::fs::read_to_string(&path).expect("preexisting slot must survive"),
                    format!("preexisting-{seq}")
                );
            }
        },
        "target_matches_case_variant_temp_retry" => {
            let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
            let raw = make_solid_rgba(16, 12, [10, 200, 30, 255]);

            let pid = std::process::id();
            let target_path = allowed_root.join(format!(".NSH-CAPTURE.TMP.{pid}.1"));
            let second_slot = allowed_root.join(format!(".nsh-capture.tmp.{pid}.2"));
            let sentinel = b"case-variant-second-slot-preserved";
            std::fs::write(&second_slot, sentinel).expect("seed second temp slot");

            let written =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &target_path.to_string_lossy(), &sys)
                    .expect("case-variant target name must skip first temp slot and succeed");
            assert_eq!(PathBuf::from(&written.path), target_path);
            assert_eq!(
                std::fs::read(&second_slot).expect("second slot must remain untouched"),
                sentinel
            );
            assert!(
                !allowed_root.join(format!(".nsh-capture.tmp.{pid}.3")).exists(),
                "third slot temp file must be renamed onto target"
            );
            let out_bytes = std::fs::read(&target_path).expect("read target png");
            let (_, _, decoded) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
                width: 16,
                height: 12,
                format: CaptureFormat::Png,
                bytes: out_bytes,
                timestamp_ms: 0.0,
            })
            .expect("decode target png");
            assert_eq!(decoded, raw.pixels);
        },
        "target_matches_case_variant_temp_exhausted" => {
            let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
            let raw = make_checkerboard_rgba(16, 12);

            let pid = std::process::id();
            let target_path = allowed_root.join(format!(".NSH-CAPTURE.TMP.{pid}.1"));
            let lower_first = allowed_root.join(format!(".nsh-capture.tmp.{pid}.1"));
            for seq in 2..=64u64 {
                let path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.{seq}"));
                std::fs::write(&path, format!("preexisting-{seq}")).expect("seed temp slot");
            }

            let err =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &target_path.to_string_lossy(), &sys)
                    .expect_err("exhausted slots after skipping ASCII case-variant target must fail");
            assert_eq!(err.code(), "EEXIST");
            assert!(
                !target_path.exists() && !lower_first.exists(),
                "neither case variant of slot 1 may be created directly"
            );
            for seq in 2..=64u64 {
                let path = allowed_root.join(format!(".nsh-capture.tmp.{pid}.{seq}"));
                assert_eq!(
                    std::fs::read_to_string(&path).expect("preexisting slot must survive"),
                    format!("preexisting-{seq}")
                );
            }
        },
        "concurrent_temp_name_race" => {
            let allowed_dir = tempfile::tempdir().expect("allowed tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let allowed_root_str = allowed_root.to_string_lossy().into_owned();
            let pid = std::process::id();

            // Run repeated barrier-synchronized concurrent pairs where writer B targets the
            // exact temp filename candidate slot expected to be claimed by writer A.
            for round in 0..8u64 {
                let expected_seq = round * 2 + 1;
                let frame_a = make_solid_rgba(64, 64, [240, round as u8, 10, 255]);
                let frame_b = make_solid_rgba(64, 64, [10, round as u8, 240, 255]);
                let path_a = allowed_root.join(format!("concurrent_a_{round}.png"));
                let path_b = allowed_root.join(format!(".nsh-capture.tmp.{pid}.{expected_seq}"));

                let barrier = Arc::new(Barrier::new(2));
                let barrier_a = barrier.clone();
                let root_a = allowed_root_str.clone();
                let path_a_str = path_a.to_string_lossy().into_owned();
                let frame_a_clone = frame_a.clone();
                let handle_a = thread::spawn(move || {
                    let sys_a = make_write_system(vec![root_a]);
                    barrier_a.wait();
                    encode_and_write_frame(&frame_a_clone, None, CaptureFormat::Png, &path_a_str, &sys_a)
                });

                let barrier_b = barrier;
                let root_b = allowed_root_str.clone();
                let path_b_str = path_b.to_string_lossy().into_owned();
                let frame_b_clone = frame_b.clone();
                let handle_b = thread::spawn(move || {
                    let sys_b = make_write_system(vec![root_b]);
                    barrier_b.wait();
                    encode_and_write_frame(&frame_b_clone, None, CaptureFormat::Png, &path_b_str, &sys_b)
                });

                handle_a
                    .join()
                    .expect("writer A panicked")
                    .expect("writer A must succeed");
                handle_b
                    .join()
                    .expect("writer B panicked")
                    .expect("writer B must succeed");

                let bytes_a = std::fs::read(&path_a).expect("target A must exist after concurrent write");
                let bytes_b = std::fs::read(&path_b).expect("target B must exist after concurrent write");
                let (_, _, decoded_a) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
                    width: 64,
                    height: 64,
                    format: CaptureFormat::Png,
                    bytes: bytes_a,
                    timestamp_ms: 0.0,
                })
                .expect("decode target A");
                let (_, _, decoded_b) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
                    width: 64,
                    height: 64,
                    format: CaptureFormat::Png,
                    bytes: bytes_b,
                    timestamp_ms: 0.0,
                })
                .expect("decode target B");
                assert_eq!(decoded_a, frame_a.pixels, "target A pixels corrupted on round {round}");
                assert_eq!(decoded_b, frame_b.pixels, "target B pixels corrupted on round {round}");
            }
        },
        #[cfg(target_os = "linux")]
        "portal_missing_bus" => {
            assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none());
            let sync_probe = nsh_screen_capture::portal::probe_screencast_portal();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            let async_probe = rt.block_on(nsh_screen_capture::portal::probe_screencast_portal_async());

            assert!(!sync_probe.available);
            assert!(!async_probe.available);
            let sync_reason = sync_probe.reason.as_deref().unwrap_or("");
            let async_reason = async_probe.reason.as_deref().unwrap_or("");
            assert!(
                sync_reason.starts_with("failed to connect to session D-Bus:"),
                "unexpected sync probe reason: {sync_reason}"
            );
            assert!(
                async_reason.starts_with("failed to connect to session D-Bus:"),
                "unexpected async probe reason: {async_reason}"
            );
        },
        #[cfg(target_os = "linux")]
        "portal_sync_async_parity" => {
            assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none());
            let sync_probe = nsh_screen_capture::portal::probe_screencast_portal();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            let async_probe = rt.block_on(nsh_screen_capture::portal::probe_screencast_portal_async());

            assert_eq!(sync_probe.available, async_probe.available);
            assert_eq!(sync_probe.version, async_probe.version);
            assert_eq!(sync_probe.available_source_types, async_probe.available_source_types);
            if let Some(reason) = &sync_probe.reason {
                assert!(
                    !reason.contains("DBUS_SESSION_BUS_ADDRESS is not set"),
                    "sync probe must not short-circuit on missing DBUS_SESSION_BUS_ADDRESS: {reason}"
                );
            }
        },
        #[cfg(target_os = "linux")]
        "portal_stalled_bus_timeout" => {
            let started = Instant::now();
            let probe = nsh_screen_capture::portal::probe_screencast_portal();
            let elapsed = started.elapsed();

            assert!(!probe.available, "stalled bus probe must report unavailable");
            let reason = probe.reason.as_deref().unwrap_or("");
            assert!(
                reason.contains("timed out"),
                "expected timeout reason on stalled session bus, got: {reason}"
            );
            assert!(
                elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(12),
                "expected bounded ~5s timeout, elapsed: {elapsed:?}"
            );
        },
        "cross_process_writer_a" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let sys = make_write_system(vec![root]);
            let red = make_solid_rgba(256, 256, [230, 20, 20, 255]);
            encode_and_write_frame(&red, None, CaptureFormat::Png, &out_path, &sys)
                .expect("cross_process_writer_a write must succeed");
        },
        "cross_process_writer_b" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let sys = make_write_system(vec![root]);
            let blue = make_solid_rgba(32, 32, [20, 20, 230, 255]);
            encode_and_write_frame(&blue, None, CaptureFormat::Png, &out_path, &sys)
                .expect("cross_process_writer_b write must succeed");
        },
        "cross_process_capture_to_file_b" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            set_backend(Some(Arc::new(ConfigurableAvailabilityBackend { available: true })));
            let sys = make_write_system(vec![root]);
            ScreenCapture::capture_to_file(
                out_path,
                Some(CaptureOptions {
                    format: Some(CaptureFormat::Png),
                    ..Default::default()
                }),
                sys,
            )
            .expect("ScreenCapture::capture_to_file must succeed under concurrent temp rename");
            set_backend(None);
        },
        #[cfg(target_os = "linux")]
        "directory_rotation_writer" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let sys = make_write_system(vec![root]);
            // 16 MiB straight RGBA write gives a measurable disk write/fsync window for rotation.
            let large = make_solid_rgba(2048, 2048, [210, 45, 30, 255]);
            encode_and_write_frame(&large, None, CaptureFormat::Rgba, &out_path, &sys)
                .expect("directory_rotation_writer must succeed cleanly");
        },
        "datadir_writer_a" => {
            let data_dir = PathBuf::from(std::env::var("NSH_SC_DATA_DIR").expect("NSH_SC_DATA_DIR"));
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let sys = make_write_system_with_data_dir(vec!["${dataDir}/captures".to_owned()], Some(data_dir));
            let red = make_solid_rgba(256, 256, [230, 20, 20, 255]);
            encode_and_write_frame(&red, None, CaptureFormat::Png, &out_path, &sys)
                .expect("datadir_writer_a must succeed");
        },
        "datadir_capture_to_file_b" => {
            let data_dir = PathBuf::from(std::env::var("NSH_SC_DATA_DIR").expect("NSH_SC_DATA_DIR"));
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            set_backend(Some(Arc::new(ConfigurableAvailabilityBackend { available: true })));
            let sys = make_write_system_with_data_dir(vec!["${dataDir}/captures".to_owned()], Some(data_dir));
            ScreenCapture::capture_to_file(
                out_path,
                Some(CaptureOptions {
                    format: Some(CaptureFormat::Png),
                    ..Default::default()
                }),
                sys,
            )
            .expect("datadir_capture_to_file_b must succeed");
            set_backend(None);
        },
        "invalid_region_precheck" => {
            let allowed_dir = tempfile::tempdir().expect("region precheck allowed");
            let outside_dir = tempfile::tempdir().expect("region precheck outside");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let outside_root = access_canonicalize(outside_dir.path()).expect("canon outside");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);

            let calls = Arc::new(AtomicUsize::new(0));
            set_backend(Some(Arc::new(CountingCaptureBackend { calls: calls.clone() })));

            let invalid_regions = [
                CaptureRegion {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 10,
                },
                CaptureRegion {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 0,
                },
                CaptureRegion {
                    x: u32::MAX,
                    y: 0,
                    width: 1,
                    height: 10,
                },
                CaptureRegion {
                    x: 0,
                    y: u32::MAX,
                    width: 10,
                    height: 1,
                },
            ];

            for region in invalid_regions {
                let err_once = ScreenCapture::capture_once(
                    Some(CaptureOptions {
                        region: Some(region),
                        ..Default::default()
                    }),
                    sys.clone(),
                )
                .expect_err("invalid region must fail capture_once before capture_raw");
                assert_eq!(err_once.code(), Some("EINVAL"));

                let err_file = ScreenCapture::capture_to_file(
                    allowed_root.join("never.png").to_string_lossy().into_owned(),
                    Some(CaptureOptions {
                        region: Some(region),
                        ..Default::default()
                    }),
                    sys.clone(),
                )
                .expect_err("invalid region must fail capture_to_file before capture_raw");
                assert_eq!(err_file.code(), Some("EINVAL"));
            }

            // Ungranted path takes priority over invalid region in capture_to_file.
            let denied = ScreenCapture::capture_to_file(
                outside_root.join("denied.png").to_string_lossy().into_owned(),
                Some(CaptureOptions {
                    region: Some(invalid_regions[0]),
                    ..Default::default()
                }),
                sys.clone(),
            )
            .expect_err("ungranted path must return ACCESS_DENIED before region validation");
            assert_eq!(denied.code(), Some(codes::ACCESS_DENIED));
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "capture_raw must never be invoked for invalid regions or denied paths"
            );

            // Valid 1x1 region invokes backend and crops cleanly.
            let valid_region = CaptureRegion {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            };
            let frame = ScreenCapture::capture_once(
                Some(CaptureOptions {
                    region: Some(valid_region),
                    format: Some(CaptureFormat::Png),
                    ..Default::default()
                }),
                sys.clone(),
            )
            .expect("valid 1x1 capture_once must succeed");
            assert_eq!((frame.width, frame.height), (1, 1));

            let file_res = ScreenCapture::capture_to_file(
                allowed_root.join("valid_1x1.png").to_string_lossy().into_owned(),
                Some(CaptureOptions {
                    region: Some(valid_region),
                    format: Some(CaptureFormat::Png),
                    ..Default::default()
                }),
                sys,
            )
            .expect("valid 1x1 capture_to_file must succeed");
            assert_eq!((file_res.width, file_res.height), (1, 1));
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            set_backend(None);
        },
        "oversized_region_precheck" => {
            assert!(backend().is_none(), "no backend should be registered");
            let allowed_dir = tempfile::tempdir().expect("oversized region allowed");
            let outside_dir = tempfile::tempdir().expect("oversized region outside");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let outside_root = access_canonicalize(outside_dir.path()).expect("canon outside");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);

            let oversized_regions = [
                CaptureRegion {
                    x: 0,
                    y: 0,
                    width: 16_384,
                    height: 4_097,
                },
                CaptureRegion {
                    x: 67_108_864,
                    y: 0,
                    width: 1,
                    height: 1,
                },
            ];

            let out_path = allowed_root.join("never_created.png");
            for region in oversized_regions {
                let err_once = ScreenCapture::capture_once(
                    Some(CaptureOptions {
                        region: Some(region),
                        ..Default::default()
                    }),
                    sys.clone(),
                )
                .expect_err("oversized region must fail capture_once with EINVAL");
                assert_eq!(err_once.code(), Some("EINVAL"));

                let err_file = ScreenCapture::capture_to_file(
                    out_path.to_string_lossy().into_owned(),
                    Some(CaptureOptions {
                        region: Some(region),
                        ..Default::default()
                    }),
                    sys.clone(),
                )
                .expect_err("oversized region must fail capture_to_file with EINVAL");
                assert_eq!(err_file.code(), Some("EINVAL"));
            }

            // Ungranted path still returns ACCESS_DENIED before region validation.
            let denied = ScreenCapture::capture_to_file(
                outside_root.join("denied.png").to_string_lossy().into_owned(),
                Some(CaptureOptions {
                    region: Some(oversized_regions[0]),
                    ..Default::default()
                }),
                sys.clone(),
            )
            .expect_err("ungranted path must return ACCESS_DENIED before region validation");
            assert_eq!(denied.code(), Some(codes::ACCESS_DENIED));

            // Exact 256 MiB boundary passes pre-validation and reaches backend lookup (UNAVAILABLE).
            let exact_boundary = CaptureRegion {
                x: 0,
                y: 0,
                width: 16_384,
                height: 4_096,
            };
            let err_once_boundary = ScreenCapture::capture_once(
                Some(CaptureOptions {
                    region: Some(exact_boundary),
                    ..Default::default()
                }),
                sys.clone(),
            )
            .expect_err("exact boundary without backend must reach UNAVAILABLE");
            assert_eq!(err_once_boundary.code(), Some(codes::UNAVAILABLE));

            let err_file_boundary = ScreenCapture::capture_to_file(
                out_path.to_string_lossy().into_owned(),
                Some(CaptureOptions {
                    region: Some(exact_boundary),
                    ..Default::default()
                }),
                sys,
            )
            .expect_err("exact boundary without backend must reach UNAVAILABLE in capture_to_file");
            assert_eq!(err_file_boundary.code(), Some(codes::UNAVAILABLE));
            assert!(!out_path.exists());
        },
        #[cfg(all(unix, not(target_os = "macos")))]
        "non_utf8_capture_to_file_precheck" => {
            assert!(backend().is_none(), "no backend should be registered");
            let allowed_dir = tempfile::tempdir().expect("non-utf8 ctf tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon allowed");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);

            let non_utf8_dir = allowed_root.join(OsString::from_vec(b"non_utf8_\xff_dir".to_vec()));
            std::fs::create_dir(&non_utf8_dir).expect("create non-utf8 dir");
            let utf8_link = allowed_root.join("utf8_link_to_non_utf8");
            std::os::unix::fs::symlink(&non_utf8_dir, &utf8_link).expect("symlink to non-utf8 dir");

            let bad_target = utf8_link.join("shot.png");
            let auth_err = authorize_output_path(&bad_target.to_string_lossy(), &sys)
                .expect_err("authorize_output_path must reject non-UTF-8 canonical target");
            assert_eq!(auth_err.code(), "EINVAL");

            let ctf_err = ScreenCapture::capture_to_file(
                bad_target.to_string_lossy().into_owned(),
                Some(CaptureOptions {
                    format: Some(CaptureFormat::Png),
                    ..Default::default()
                }),
                sys.clone(),
            )
            .expect_err("capture_to_file must reject non-UTF-8 target with EINVAL before backend lookup");
            assert_eq!(ctf_err.code(), Some("EINVAL"));
            assert!(!non_utf8_dir.join("shot.png").exists());

            // Control: UTF-8 canonical symlink passes authorization and reaches backend lookup.
            let ok_dir = allowed_root.join("utf8_ok_dir");
            std::fs::create_dir(&ok_dir).expect("create utf8 ok dir");
            let ok_link = allowed_root.join("utf8_ok_link");
            std::os::unix::fs::symlink(&ok_dir, &ok_link).expect("symlink to utf8 ok dir");

            let ok_target = ok_link.join("shot.png");
            let ok_err = ScreenCapture::capture_to_file(
                ok_target.to_string_lossy().into_owned(),
                Some(CaptureOptions {
                    format: Some(CaptureFormat::Png),
                    ..Default::default()
                }),
                sys,
            )
            .expect_err("UTF-8 target without backend must reach UNAVAILABLE");
            assert_eq!(ok_err.code(), Some(codes::UNAVAILABLE));
            assert!(!ok_dir.join("shot.png").exists());
        },
        #[cfg(target_os = "linux")]
        "same_dir_symlink_writer" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let result_file = std::env::var("NSH_SC_RESULT_FILE").expect("NSH_SC_RESULT_FILE");
            let sys = make_write_system(vec![root]);
            let large = make_solid_rgba(2048, 2048, [40, 180, 90, 255]);
            let res = encode_and_write_frame(&large, None, CaptureFormat::Rgba, &out_path, &sys)
                .expect("same_dir_symlink_writer must succeed");
            std::fs::write(&result_file, &res.path).expect("record returned path");
        },
        #[cfg(target_os = "linux")]
        "same_dir_symlink_non_utf8_writer" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let result_file = std::env::var("NSH_SC_RESULT_FILE").expect("NSH_SC_RESULT_FILE");
            let sys = make_write_system(vec![root]);
            let large = make_solid_rgba(2048, 2048, [40, 180, 90, 255]);
            let status = match encode_and_write_frame(&large, None, CaptureFormat::Rgba, &out_path, &sys) {
                Ok(res) => format!("OK:{}", res.path),
                Err(err) => format!("ERR:{}", err.code()),
            };
            std::fs::write(&result_file, status).expect("record non-utf8 outcome");
        },
        #[cfg(unix)]
        "shared_lock_fifo_fast_fail" => {
            let root = PathBuf::from(std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT"));
            let sys = make_write_system(vec![root.to_string_lossy().into_owned()]);
            let raw = make_solid_rgba(8, 8, [255, 10, 10, 255]);
            let out_path = root.join("fifo_blocked.png");

            let started = Instant::now();
            let err =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
                    .expect_err("FIFO at shared lock path must fail immediately");
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(2),
                "FIFO lock path must fail fast without blocking, elapsed: {elapsed:?}, err: {err}"
            );
            assert_eq!(err.code(), "EINVAL");
            assert!(!out_path.exists(), "output file must not be created when lock open fails");
        },
        #[cfg(unix)]
        "overlong_filename_under_lock" => {
            let data_dir = PathBuf::from(std::env::var("NSH_SC_DATA_DIR").expect("NSH_SC_DATA_DIR"));
            let captures_dir = data_dir.join("captures");
            let sys = make_write_system_with_data_dir(vec!["${dataDir}/captures".to_owned()], Some(data_dir));
            let raw = make_solid_rgba(8, 8, [5, 15, 25, 255]);

            let overlong_name = format!("{}.png", "a".repeat(252));
            assert_eq!(overlong_name.len(), 256);
            let direct_overlong = captures_dir.join(&overlong_name).to_string_lossy().into_owned();
            let placeholder_overlong = format!("${{dataDir}}/captures/{overlong_name}");
            let non_dir_ancestor = captures_dir
                .join("not_a_dir.txt")
                .join("shot.png")
                .to_string_lossy()
                .into_owned();

            for candidate in [&direct_overlong, &placeholder_overlong, &non_dir_ancestor] {
                let started = Instant::now();
                let err = encode_and_write_frame(&raw, None, CaptureFormat::Png, candidate, &sys)
                    .expect_err("deterministic invalid path must fail fast under locked dir");
                let elapsed = started.elapsed();
                assert!(
                    elapsed < Duration::from_secs(2),
                    "deterministic invalid path `{candidate}` must fail in <2s, took {elapsed:?} ({err})"
                );
                assert_eq!(err.code(), "EINVAL", "unexpected error for `{candidate}`: {err}");

                let started_ctf = Instant::now();
                let ctf_err = ScreenCapture::capture_to_file(
                    candidate.clone(),
                    Some(CaptureOptions {
                        format: Some(CaptureFormat::Png),
                        ..Default::default()
                    }),
                    sys.clone(),
                )
                .expect_err("capture_to_file must fail fast for deterministic invalid path");
                let elapsed_ctf = started_ctf.elapsed();
                assert!(
                    elapsed_ctf < Duration::from_secs(2),
                    "capture_to_file for `{candidate}` must fail in <2s, took {elapsed_ctf:?}"
                );
                assert_eq!(ctf_err.code(), Some("EINVAL"));
            }
        },
        #[cfg(unix)]
        "ancestor_symlink_rotator" => {
            let slot_path = PathBuf::from(std::env::var("NSH_SC_SLOT_PATH").expect("NSH_SC_SLOT_PATH"));
            let outside_root =
                PathBuf::from(std::env::var("NSH_SC_OUTSIDE_ROOT").expect("NSH_SC_OUTSIDE_ROOT"));
            let stop_flag = PathBuf::from(std::env::var("NSH_SC_STOP_FLAG").expect("NSH_SC_STOP_FLAG"));
            let parent = slot_path.parent().expect("slot parent").to_path_buf();
            let backup_dir = parent.join("slot_backup");
            let temp_sym = parent.join("slot_sym_staging");

            while !stop_flag.exists() {
                // Replace `slot` directory with a symlink pointing to `outside_root`.
                if std::fs::rename(&slot_path, &backup_dir).is_ok() {
                    let _ = std::fs::remove_file(&temp_sym);
                    let _ = std::os::unix::fs::symlink(&outside_root, &temp_sym);
                    let _ = std::fs::rename(&temp_sym, &slot_path);
                    thread::sleep(Duration::from_micros(200));
                    // Swap back to the real directory.
                    let _ = std::fs::remove_file(&slot_path);
                    let _ = std::fs::rename(&backup_dir, &slot_path);
                    thread::sleep(Duration::from_micros(200));
                }
            }
            if backup_dir.exists() {
                let _ = std::fs::remove_file(&slot_path);
                let _ = std::fs::rename(&backup_dir, &slot_path);
            }
        },
        #[cfg(unix)]
        "umask_022_private_mode" => {
            let allowed_dir = tempfile::tempdir().expect("umask 022 tempdir");
            let allowed_root = access_canonicalize(allowed_dir.path()).expect("canon umask dir");
            let sys = make_write_system(vec![allowed_root.to_string_lossy().into_owned()]);
            let first_frame = make_solid_rgba(12, 10, [200, 30, 40, 255]);
            let second_frame = make_solid_rgba(12, 10, [30, 40, 200, 255]);

            // 1. Newly created screenshot under umask 022 must have mode 0600 (no group/other bits).
            let new_path = allowed_root.join("fresh_private.png");
            encode_and_write_frame(&first_frame, None, CaptureFormat::Png, &new_path.to_string_lossy(), &sys)
                .expect("fresh write under umask 022 must succeed");
            let new_mode = std::fs::metadata(&new_path)
                .expect("metadata new")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(new_mode, 0o600, "newly created screenshot must be 0600, got {new_mode:o}");
            let (_, _, decoded_new) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
                width: 12,
                height: 10,
                format: CaptureFormat::Png,
                bytes: std::fs::read(&new_path).expect("read fresh private png"),
                timestamp_ms: 0.0,
            })
            .expect("decode fresh private png");
            assert_eq!(decoded_new, first_frame.pixels);

            // 2. Overwriting an existing 0600 file under umask 022 must preserve 0600 (no widening to 0644).
            let existing_path = allowed_root.join("existing_private.png");
            std::fs::write(&existing_path, b"old-secret-data").expect("seed existing private file");
            std::fs::set_permissions(&existing_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod existing to 0600");
            encode_and_write_frame(
                &second_frame,
                None,
                CaptureFormat::Png,
                &existing_path.to_string_lossy(),
                &sys,
            )
            .expect("overwrite of 0600 file under umask 022 must succeed");
            let overwritten_mode = std::fs::metadata(&existing_path)
                .expect("metadata overwritten")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                overwritten_mode, 0o600,
                "overwritten screenshot must remain 0600, got {overwritten_mode:o}"
            );
            let (_, _, decoded_overwritten) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
                width: 12,
                height: 10,
                format: CaptureFormat::Png,
                bytes: std::fs::read(&existing_path).expect("read overwritten private png"),
                timestamp_ms: 0.0,
            })
            .expect("decode overwritten private png");
            assert_eq!(decoded_overwritten, second_frame.pixels);
        },
        #[cfg(target_os = "linux")]
        "local_dir_fd_lock_contended" => {
            let root = PathBuf::from(std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT"));
            let sys = make_write_system(vec![root.to_string_lossy().into_owned()]);
            let raw = make_solid_rgba(8, 8, [180, 60, 60, 255]);
            let out_path = root.join("blocked_by_dir_fd.png");
            let err =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
                    .expect_err("local dir with externally locked FD must return ETIMEDOUT");
            assert_eq!(err.code(), "ETIMEDOUT");
            assert!(!out_path.exists());
        },
        #[cfg(unix)]
        "unauthorized_dangling_symlink_no_lock" => {
            let allowed_root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let dangling = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let raw = make_solid_rgba(8, 8, [40, 80, 120, 255]);

            for write_roots in [Vec::new(), vec![allowed_root]] {
                let sys = make_write_system(write_roots);

                let started = Instant::now();
                let err = encode_and_write_frame(&raw, None, CaptureFormat::Png, &dangling, &sys)
                    .expect_err("unauthorized dangling symlink must fail");
                let elapsed = started.elapsed();
                assert!(
                    elapsed < Duration::from_secs(2),
                    "unauthorized dangling symlink must fail fast without waiting on dir lock, elapsed: {elapsed:?}"
                );
                assert_eq!(err.code(), "EINVAL", "expected EINVAL, got: {err}");

                let started_ctf = Instant::now();
                let ctf_err = ScreenCapture::capture_to_file(
                    dangling.clone(),
                    Some(CaptureOptions {
                        format: Some(CaptureFormat::Png),
                        ..Default::default()
                    }),
                    sys,
                )
                .expect_err("capture_to_file on unauthorized dangling symlink must fail");
                let elapsed_ctf = started_ctf.elapsed();
                assert!(
                    elapsed_ctf < Duration::from_secs(2),
                    "capture_to_file must fail fast without waiting on dir lock, elapsed: {elapsed_ctf:?}"
                );
                assert_eq!(ctf_err.code(), Some("EINVAL"));
            }
        },
        #[cfg(windows)]
        "windows_lock_dir_fallback_writer" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH");
            let sys = make_write_system(vec![root]);
            let raw = make_solid_rgba(8, 8, [50, 160, 210, 255]);
            let written = encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path, &sys)
                .expect("windows lock dir fallback write must succeed");
            let (_, _, decoded) = decode_to_rgba(&nsh_screen_capture::CaptureFrame {
                width: 8,
                height: 8,
                format: CaptureFormat::Png,
                bytes: std::fs::read(&written.path).expect("read written png"),
                timestamp_ms: 0.0,
            })
            .expect("decode written png");
            assert_eq!(decoded, raw.pixels);
        },
        #[cfg(windows)]
        "windows_lock_path_expect_einval" => {
            let root = std::env::var("NSH_SC_SHARED_ROOT").expect("NSH_SC_SHARED_ROOT");
            let out_path = PathBuf::from(std::env::var("NSH_SC_OUT_PATH").expect("NSH_SC_OUT_PATH"));
            let sys = make_write_system(vec![root]);
            let raw = make_solid_rgba(8, 8, [220, 40, 40, 255]);
            let err =
                encode_and_write_frame(&raw, None, CaptureFormat::Png, &out_path.to_string_lossy(), &sys)
                    .expect_err("directory or junction at lock path must fail with EINVAL");
            assert_eq!(err.code(), "EINVAL", "expected EINVAL, got: {err}");
            assert!(!out_path.exists(), "output file must not be created on invalid lock path");
        },
        other => panic!("unknown subprocess test case: {other}"),
    }
}
