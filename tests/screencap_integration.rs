//! Pure-Rust integration tests for `libscreencap` (zero NSH runtime dependencies).

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use libscreencap::{
    CaptureError, CaptureFormat, CaptureFrame, CaptureOptions, CaptureRegion, ERR_ACCESS_DENIED,
    ERR_FEATURE_UNAVAILABLE_ON_PLATFORM, ERR_TIMED_OUT, MAX_FRAME_RGBA_BYTES, RawRgbaFrame,
    ResolvedCaptureOptions, capture_with_options, clamp_region, crop_rgba, decode_to_rgba, encode_frame,
    validate_raw_frame, validate_region, validate_region_pre_capture,
};
#[cfg(target_os = "linux")]
use libscreencap::{CapturePermissionStatus, is_capture_available, query_permission_status};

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

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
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

    let mut chunk_type_and_data = Vec::with_capacity(4 + payload.len());
    chunk_type_and_data.extend_from_slice(b"tEXt");
    chunk_type_and_data.extend_from_slice(&payload);
    let crc = png_crc32(&chunk_type_and_data);

    let mut out = Vec::with_capacity(png_bytes.len() + 12 + payload.len());
    out.extend_from_slice(&png_bytes[..33]);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&chunk_type_and_data);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&png_bytes[33..]);
    out
}

#[test]
fn rgba_crop_and_png_jpeg_encoding_roundtrip() {
    let frame = make_checkerboard_rgba(64, 48);

    assert_eq!(
        validate_region(
            64,
            48,
            CaptureRegion {
                x: 0,
                y: 0,
                width: 0,
                height: 10,
            },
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
                height: 10,
            },
        )
        .unwrap_err()
        .code(),
        "EINVAL"
    );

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
            height: 8,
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
                height: 10,
            },
        )
        .unwrap_err()
        .code(),
        "EINVAL"
    );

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

    let jpeg_frame = encode_frame(&cropped, CaptureFormat::Jpeg).expect("encode jpeg");
    assert!(jpeg_frame.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    let (jw, jh, jpeg_rgba) = decode_to_rgba(&jpeg_frame).expect("decode jpeg");
    assert_eq!((jw, jh), (24, 16));
    assert_eq!(jpeg_rgba.len(), 24 * 16 * 4);

    let raw_frame = encode_frame(&cropped, CaptureFormat::Rgba).expect("encode rgba");
    assert_eq!(raw_frame.bytes, cropped.pixels);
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

    let (pw, ph, png_pixels) = decode_to_rgba(&png).expect("valid png decode");
    assert_eq!((pw, ph), (32, 24));
    assert_eq!(png_pixels, raw.pixels);
    let (jw, jh, _) = decode_to_rgba(&jpeg).expect("valid jpeg decode");
    assert_eq!((jw, jh), (32, 24));

    let mut png_labeled_jpeg = png.clone();
    png_labeled_jpeg.format = CaptureFormat::Jpeg;
    assert_eq!(
        decode_to_rgba(&png_labeled_jpeg)
            .expect_err("PNG bytes labeled as JPEG must fail")
            .code(),
        "EINVAL"
    );

    let mut jpeg_labeled_png = jpeg;
    jpeg_labeled_png.format = CaptureFormat::Png;
    assert_eq!(
        decode_to_rgba(&jpeg_labeled_png)
            .expect_err("JPEG bytes labeled as PNG must fail")
            .code(),
        "EINVAL"
    );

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
    let oversized_png = CaptureFrame {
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
    let oversized_rgba = CaptureFrame {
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
    let pre_err = validate_region_pre_capture(CaptureRegion {
        x: 0,
        y: 0,
        width: 16_384,
        height: 9_000,
    })
    .expect_err("oversized region pre-capture check must fail");
    assert_eq!(pre_err.code(), "EINVAL");

    let resolved = ResolvedCaptureOptions::from_options(Some(CaptureOptions {
        region: Some(CaptureRegion {
            x: 0,
            y: 0,
            width: 0,
            height: 10,
        }),
        ..Default::default()
    }));
    assert_eq!(
        capture_with_options(&resolved)
            .expect_err("zero-width region must fail pre-capture")
            .code(),
        "EINVAL"
    );
}

#[test]
fn decode_to_rgba_supports_16bit_rgba16_png_within_output_limit() {
    let (width, height) = (16u32, 8u32);
    let mut pixels_be = Vec::with_capacity((width as usize) * (height as usize) * 8);
    for _ in 0..(width * height) {
        pixels_be.extend_from_slice(&0x8080u16.to_ne_bytes());
        pixels_be.extend_from_slice(&0x4040u16.to_ne_bytes());
        pixels_be.extend_from_slice(&0xFFFFu16.to_ne_bytes());
        pixels_be.extend_from_slice(&0xFFFFu16.to_ne_bytes());
    }
    let mut png_bytes = Vec::new();
    PngEncoder::new(&mut png_bytes)
        .write_image(&pixels_be, width, height, ExtendedColorType::Rgba16)
        .expect("encode 16-bit RGBA16 PNG");

    let frame = CaptureFrame {
        width,
        height,
        format: CaptureFormat::Png,
        bytes: png_bytes,
        timestamp_ms: 0.0,
    };
    let (dw, dh, decoded) = decode_to_rgba(&frame).expect("decode 16-bit RGBA16 PNG");
    assert_eq!((dw, dh), (width, height));
    assert_eq!(decoded.len(), (width as usize) * (height as usize) * 4);
    assert_eq!(&decoded[0..4], &[0x80, 0x40, 0xFF, 0xFF]);
}

#[test]
fn decode_to_rgba_probes_max_width_rgba16_png_with_text_chunk() {
    let (width, height) = (16_384u32, 1u32);
    let mut pixels_be = Vec::with_capacity((width as usize) * 8);
    for _ in 0..width {
        pixels_be.extend_from_slice(&0x8080u16.to_ne_bytes());
        pixels_be.extend_from_slice(&0x4040u16.to_ne_bytes());
        pixels_be.extend_from_slice(&0xFFFFu16.to_ne_bytes());
        pixels_be.extend_from_slice(&0xFFFFu16.to_ne_bytes());
    }
    let mut png_bytes = Vec::new();
    PngEncoder::new(&mut png_bytes)
        .write_image(&pixels_be, width, height, ExtendedColorType::Rgba16)
        .expect("encode wide RGBA16 PNG");
    let png_with_text = inject_png_text_chunk(&png_bytes, "Comment", "wide-probe");

    let frame = CaptureFrame {
        width,
        height,
        format: CaptureFormat::Png,
        bytes: png_with_text,
        timestamp_ms: 0.0,
    };
    let (dw, dh, decoded) = decode_to_rgba(&frame).expect("decode wide RGBA16 PNG with tEXt chunk");
    assert_eq!((dw, dh), (width, height));
    assert_eq!(decoded.len(), (width as usize) * 4);
    assert_eq!(&decoded[0..4], &[0x80, 0x40, 0xFF, 0xFF]);
}

#[test]
fn error_codes_and_std_io_conversion_are_stable() {
    let denied = CaptureError::AccessDenied {
        message: "denied".to_owned(),
        permission: "fs",
        resource: "/tmp/out.png".to_owned(),
    };
    assert_eq!(denied.code(), ERR_ACCESS_DENIED);

    let unavailable = CaptureError::Unavailable("missing".to_owned());
    assert_eq!(unavailable.code(), ERR_FEATURE_UNAVAILABLE_ON_PLATFORM);

    let cancelled = CaptureError::Cancelled("cancelled".to_owned());
    assert_eq!(cancelled.code(), "ECANCELED");

    let timed_out = CaptureError::from(std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout"));
    assert_eq!(timed_out.code(), ERR_TIMED_OUT);

    let not_found = CaptureError::from(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
    assert_eq!(not_found.code(), "ENOENT");
}

#[cfg(target_os = "linux")]
#[test]
fn spa_video_frame_extraction_handles_flags_and_ring_buffer_wrap() {
    use libscreencap::portal::{
        SPA_CHUNK_FLAG_CORRUPTED, SPA_CHUNK_FLAG_EMPTY, SpaVideoPixelFormat, extract_spa_video_frame_rgba,
    };

    let bgra = vec![
        30, 20, 10, 200, 70, 60, 50, 210, 110, 100, 90, 220, 150, 140, 130, 230,
    ];
    let expected_rgba = vec![
        10, 20, 30, 200, 50, 60, 70, 210, 90, 100, 110, 220, 130, 140, 150, 230,
    ];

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

    let extracted = extract_spa_video_frame_rgba(&bgra, 0, 0, 16, 0, 2, 2, SpaVideoPixelFormat::Bgra)
        .expect("zero stride");
    assert_eq!(extracted, expected_rgba);

    // Wrapped ring buffer starting at offset 8 inside 16-byte buffer.
    let mut wrapped = vec![0u8; 16];
    wrapped[8..16].copy_from_slice(&bgra[0..8]);
    wrapped[0..8].copy_from_slice(&bgra[8..16]);
    let unwrapped = extract_spa_video_frame_rgba(&wrapped, 0, 8, 16, 8, 2, 2, SpaVideoPixelFormat::Bgra)
        .expect("ring wrap");
    assert_eq!(unwrapped, expected_rgba);

    // Negative stride (bottom-up rows flipped to top-down).
    let mut bottom_up = Vec::new();
    bottom_up.extend_from_slice(&bgra[8..16]);
    bottom_up.extend_from_slice(&bgra[0..8]);
    let flipped = extract_spa_video_frame_rgba(&bottom_up, 0, 0, 16, -8, 2, 2, SpaVideoPixelFormat::Bgra)
        .expect("negative stride");
    assert_eq!(flipped, expected_rgba);

    // BGRx forces opaque alpha = 255.
    let bgrx =
        extract_spa_video_frame_rgba(&bgra, 0, 0, 16, 8, 2, 2, SpaVideoPixelFormat::Bgrx).expect("bgrx");
    assert_eq!(&bgrx[0..4], &[10, 20, 30, 255]);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_portal_source_resolution_and_probe_inside_tokio_runtime() {
    use libscreencap::CaptureSourceKind;
    use libscreencap::portal::{
        PORTAL_MONITOR_SOURCE_ID, PORTAL_WINDOW_SOURCE_ID, probe_screencast_portal,
        resolve_portal_source_types,
    };

    assert_eq!(resolve_portal_source_types(None, None).expect("default monitor"), 1);
    assert_eq!(
        resolve_portal_source_types(None, Some(CaptureSourceKind::Window)).expect("window kind"),
        2
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_MONITOR_SOURCE_ID), None).expect("monitor id"),
        1
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_WINDOW_SOURCE_ID), None).expect("window id"),
        2
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_MONITOR_SOURCE_ID), Some(CaptureSourceKind::Window))
            .expect_err("monitor+window conflict")
            .code(),
        "EINVAL"
    );
    assert_eq!(
        resolve_portal_source_types(Some(PORTAL_WINDOW_SOURCE_ID), Some(CaptureSourceKind::Display))
            .expect_err("window+display conflict")
            .code(),
        "EINVAL"
    );
    assert_eq!(
        resolve_portal_source_types(Some("portal:unknown"), None)
            .expect_err("unknown id")
            .code(),
        "EINVAL"
    );

    assert!(!is_capture_available());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let probe = rt.block_on(async { probe_screencast_portal() });
    let status = query_permission_status();
    if probe.available {
        assert_eq!(status, CapturePermissionStatus::NotDetermined);
    } else {
        assert_eq!(status, CapturePermissionStatus::Unavailable);
        assert!(probe.reason.is_some());
    }
}
