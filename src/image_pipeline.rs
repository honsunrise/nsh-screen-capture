//! RGBA region cropping, PNG/JPEG encoding/decoding, and capability-checked file output.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions, TryLockError};
use std::io::{Cursor, Write};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits};
use nsh_core::access::{FileRefusal, canonicalize as access_canonicalize};
use nsh_core::element::System;

use crate::error::CaptureError;
use crate::types::{CaptureFileResult, CaptureFormat, CaptureFrame, CaptureRegion, RawRgbaFrame};

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);
static DIR_WRITE_LOCKS: LazyLock<Mutex<HashMap<DirLockKey, Weak<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const MAX_TMP_CREATE_ATTEMPTS: usize = 64;
const MAX_DIR_RELOCATE_RETRIES: usize = 8;
const DIR_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DirLockKey {
    DeviceInode { dev: u64, ino: u64 },
    Path(PathBuf),
}

#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DirLockKey(PathBuf);

fn dir_lock_key(dir: &Path) -> DirLockKey {
    let target = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    #[cfg(unix)]
    {
        if let Ok(meta) = fs::metadata(target) {
            return DirLockKey::DeviceInode {
                dev: meta.dev(),
                ino: meta.ino(),
            };
        }
        DirLockKey::Path(access_canonicalize(target).unwrap_or_else(|_| target.to_path_buf()))
    }
    #[cfg(not(unix))]
    {
        DirLockKey(access_canonicalize(target).unwrap_or_else(|_| target.to_path_buf()))
    }
}

fn get_dir_mutex_for_key(key: DirLockKey) -> Arc<Mutex<()>> {
    let mut map = DIR_WRITE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    map.retain(|_, weak| weak.strong_count() > 0);
    let mutex = Arc::new(Mutex::new(()));
    map.insert(key, Arc::downgrade(&mutex));
    mutex
}

/// Maximum uncompressed RGBA8 frame buffer size accepted by both encoding and decoding (256 MiB).
pub const MAX_FRAME_RGBA_BYTES: usize = 256 * 1024 * 1024;
const DECODER_SCRATCH_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

fn validate_frame_dimensions(width: u32, height: u32) -> Result<usize, CaptureError> {
    if width == 0 || height == 0 {
        return Err(CaptureError::InvalidInput(
            "capture frame dimensions must be non-zero".to_owned(),
        ));
    }
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| CaptureError::InvalidInput("frame byte size overflows usize".to_owned()))?;
    if expected > MAX_FRAME_RGBA_BYTES {
        return Err(CaptureError::InvalidInput(format!(
            "frame RGBA size {expected} bytes ({width}x{height}) exceeds maximum supported limit of {MAX_FRAME_RGBA_BYTES} bytes"
        )));
    }
    Ok(expected)
}

/// Validates that `frame` has non-zero dimensions, fits within [`MAX_FRAME_RGBA_BYTES`],
/// and has exact straight RGBA8 byte length.
pub fn validate_raw_frame(frame: &RawRgbaFrame) -> Result<(), CaptureError> {
    let expected = validate_frame_dimensions(frame.width, frame.height)?;
    if frame.pixels.len() != expected {
        return Err(CaptureError::InvalidInput(format!(
            "RGBA buffer length {} does not match {}x{}x4 ({expected})",
            frame.pixels.len(),
            frame.width,
            frame.height
        )));
    }
    Ok(())
}

/// Validates that `region` is non-zero, does not overflow `u32`, and that the smallest frame
/// able to contain `region` (`(x + width) x (y + height)`) fits within [`MAX_FRAME_RGBA_BYTES`].
pub(crate) fn validate_region_pre_capture(region: CaptureRegion) -> Result<CaptureRegion, CaptureError> {
    let valid = validate_region(u32::MAX, u32::MAX, region)?;
    let min_width = valid.x + valid.width;
    let min_height = valid.y + valid.height;
    validate_frame_dimensions(min_width, min_height)?;
    Ok(valid)
}

/// Validates that `region` is non-zero and strictly inside `frame_width x frame_height`.
pub fn validate_region(
    frame_width: u32,
    frame_height: u32,
    region: CaptureRegion,
) -> Result<CaptureRegion, CaptureError> {
    if region.width == 0 || region.height == 0 {
        return Err(CaptureError::InvalidInput(
            "capture region width and height must be non-zero".to_owned(),
        ));
    }
    let right = region
        .x
        .checked_add(region.width)
        .ok_or_else(|| CaptureError::InvalidInput("capture region x + width overflows u32".to_owned()))?;
    let bottom = region
        .y
        .checked_add(region.height)
        .ok_or_else(|| CaptureError::InvalidInput("capture region y + height overflows u32".to_owned()))?;
    if right > frame_width || bottom > frame_height {
        return Err(CaptureError::InvalidInput(format!(
            "capture region ({}, {}, {}x{}) exceeds frame bounds {}x{}",
            region.x, region.y, region.width, region.height, frame_width, frame_height
        )));
    }
    Ok(region)
}

/// Clamps `region` to `frame_width x frame_height`, rejecting zero dimensions or origins
/// entirely outside the frame.
pub fn clamp_region(
    frame_width: u32,
    frame_height: u32,
    region: CaptureRegion,
) -> Result<CaptureRegion, CaptureError> {
    if region.width == 0 || region.height == 0 {
        return Err(CaptureError::InvalidInput(
            "capture region width and height must be non-zero".to_owned(),
        ));
    }
    if region.x >= frame_width || region.y >= frame_height {
        return Err(CaptureError::InvalidInput(format!(
            "capture region origin ({}, {}) is outside frame bounds {}x{}",
            region.x, region.y, frame_width, frame_height
        )));
    }
    let clamped_w = region.width.min(frame_width - region.x);
    let clamped_h = region.height.min(frame_height - region.y);
    Ok(CaptureRegion {
        x: region.x,
        y: region.y,
        width: clamped_w,
        height: clamped_h,
    })
}

/// Crops `frame` to `region` after validating frame invariants and strict region bounds.
pub fn crop_rgba(frame: &RawRgbaFrame, region: CaptureRegion) -> Result<RawRgbaFrame, CaptureError> {
    validate_raw_frame(frame)?;
    let valid = validate_region(frame.width, frame.height, region)?;

    let src_stride = frame.width as usize * 4;
    let dst_stride = valid.width as usize * 4;
    let mut cropped = Vec::with_capacity(dst_stride * valid.height as usize);
    let x_byte = valid.x as usize * 4;

    for row in 0..valid.height as usize {
        let src_row_start = (valid.y as usize + row) * src_stride + x_byte;
        let src_row_end = src_row_start + dst_stride;
        cropped.extend_from_slice(&frame.pixels[src_row_start..src_row_end]);
    }

    Ok(RawRgbaFrame {
        width: valid.width,
        height: valid.height,
        pixels: cropped,
        timestamp_ms: frame.timestamp_ms,
    })
}

/// Encodes `frame` into `format` (`png`, `jpeg`, or straight `rgba`).
pub fn encode_frame(frame: &RawRgbaFrame, format: CaptureFormat) -> Result<CaptureFrame, CaptureError> {
    validate_raw_frame(frame)?;
    let bytes = match format {
        CaptureFormat::Rgba => frame.pixels.clone(),
        CaptureFormat::Png => {
            let mut out = Vec::new();
            let encoder = PngEncoder::new(&mut out);
            encoder
                .write_image(&frame.pixels, frame.width, frame.height, ExtendedColorType::Rgba8)
                .map_err(|err| CaptureError::Encode(format!("PNG encode failed: {err}")))?;
            out
        },
        CaptureFormat::Jpeg => {
            let rgb = rgba_to_rgb(&frame.pixels);
            let mut out = Vec::new();
            let encoder = JpegEncoder::new_with_quality(&mut out, 90);
            encoder
                .write_image(&rgb, frame.width, frame.height, ExtendedColorType::Rgb8)
                .map_err(|err| CaptureError::Encode(format!("JPEG encode failed: {err}")))?;
            out
        },
    };

    Ok(CaptureFrame {
        width: frame.width,
        height: frame.height,
        format,
        bytes,
        timestamp_ms: frame.timestamp_ms,
    })
}

fn decode_max_alloc_bytes(expected_rgba_bytes: usize) -> u64 {
    (expected_rgba_bytes as u64)
        .saturating_mul(2)
        .saturating_add(DECODER_SCRATCH_HEADROOM_BYTES)
}

fn probe_limits_for_frame(expected_rgba_bytes: usize) -> Limits {
    let mut limits = Limits::default();
    let decode_budget = decode_max_alloc_bytes(expected_rgba_bytes);
    limits.max_alloc = Some(limits.max_alloc.unwrap_or(0).max(decode_budget));
    limits
}

/// Decodes a [`CaptureFrame`] into `(width, height, straight_rgba8)`.
pub fn decode_to_rgba(frame: &CaptureFrame) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    let expected_rgba_bytes = validate_frame_dimensions(frame.width, frame.height)?;
    match frame.format {
        CaptureFormat::Rgba => {
            let raw = RawRgbaFrame {
                width: frame.width,
                height: frame.height,
                pixels: frame.bytes.clone(),
                timestamp_ms: frame.timestamp_ms,
            };
            validate_raw_frame(&raw)?;
            Ok((raw.width, raw.height, raw.pixels))
        },
        CaptureFormat::Png | CaptureFormat::Jpeg => {
            let expected_format = match frame.format {
                CaptureFormat::Png => ImageFormat::Png,
                CaptureFormat::Jpeg => ImageFormat::Jpeg,
                CaptureFormat::Rgba => unreachable!(),
            };
            let mut probe_reader = ImageReader::new(Cursor::new(&frame.bytes))
                .with_guessed_format()
                .map_err(|err| CaptureError::Encode(format!("image format probe failed: {err}")))?;
            if let Some(detected) = probe_reader.format()
                && detected != expected_format
            {
                return Err(CaptureError::InvalidInput(format!(
                    "capture frame format {:?} does not match detected image format {:?}",
                    frame.format, detected
                )));
            }
            probe_reader.limits(probe_limits_for_frame(expected_rgba_bytes));
            let (header_w, header_h) = probe_reader
                .into_dimensions()
                .map_err(|err| CaptureError::Encode(format!("image decode failed: {err}")))?;
            if header_w == 0 || header_h == 0 {
                return Err(CaptureError::InvalidInput("decoded image has zero dimension".to_owned()));
            }
            if header_w != frame.width || header_h != frame.height {
                return Err(CaptureError::InvalidInput(format!(
                    "capture frame dimensions {}x{} do not match decoded image dimensions {header_w}x{header_h}",
                    frame.width, frame.height
                )));
            }

            let mut limits = Limits::default();
            limits.max_image_width = Some(frame.width);
            limits.max_image_height = Some(frame.height);
            // Allow up to 2x RGBA8 bytes for intermediate 16-bit RGBA16 PNG decoding plus scratch headroom,
            // while still enforcing the 256 MiB RGBA8 output bound checked above.
            limits.max_alloc = Some(decode_max_alloc_bytes(expected_rgba_bytes));

            let mut reader = ImageReader::with_format(Cursor::new(&frame.bytes), expected_format);
            reader.limits(limits);
            let decoded = reader
                .decode()
                .map_err(|err| CaptureError::Encode(format!("image decode failed: {err}")))?;
            let rgba = decoded.to_rgba8();
            let (w, h) = rgba.dimensions();
            if w != frame.width || h != frame.height {
                return Err(CaptureError::InvalidInput(format!(
                    "capture frame dimensions {}x{} do not match decoded image dimensions {w}x{h}",
                    frame.width, frame.height
                )));
            }
            Ok((w, h, rgba.into_raw()))
        },
    }
}

fn has_directory_suffix(output_path: &str) -> bool {
    #[cfg(windows)]
    {
        output_path == "."
            || output_path.ends_with('/')
            || output_path.ends_with('\\')
            || output_path.ends_with("/.")
            || output_path.ends_with("\\.")
    }
    #[cfg(not(windows))]
    {
        output_path == "." || output_path.ends_with('/') || output_path.ends_with("/.")
    }
}

enum AuthorizeOutcome {
    Ok(PathBuf),
    RetryableResolution(CaptureError),
    Fatal(CaptureError),
}

fn is_potentially_retryable_path(output_path: &str) -> bool {
    if has_directory_suffix(output_path) {
        return false;
    }
    if output_path.starts_with("${") {
        return true;
    }
    let path = Path::new(output_path);
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

fn authorize_output_path_once(output_path: &str, sys: &System) -> AuthorizeOutcome {
    if output_path.trim().is_empty() {
        return AuthorizeOutcome::Fatal(CaptureError::InvalidInput(
            "output path must not be empty".to_owned(),
        ));
    }
    if output_path.contains('\0') {
        return AuthorizeOutcome::Fatal(CaptureError::InvalidInput(
            "output path must not contain NUL bytes".to_owned(),
        ));
    }
    let has_dir_suffix = has_directory_suffix(output_path);
    let data_dir = sys.data_dir.as_deref().unwrap_or_else(|| Path::new(""));
    let resolved =
        match sys
            .access
            .authorize_file_with_paths(Path::new(output_path), data_dir, &sys.paths, true)
        {
            Ok(resolved) => resolved,
            Err(FileRefusal::NotGranted(message)) => {
                return AuthorizeOutcome::Fatal(CaptureError::AccessDenied {
                    message,
                    permission: "fs",
                    resource: output_path.to_owned(),
                });
            },
            Err(FileRefusal::Invalid(message)) => {
                let err = CaptureError::InvalidInput(message);
                return if is_potentially_retryable_path(output_path) {
                    AuthorizeOutcome::RetryableResolution(err)
                } else {
                    AuthorizeOutcome::Fatal(err)
                };
            },
            Err(other) => {
                return AuthorizeOutcome::Fatal(CaptureError::AccessDenied {
                    message: other.to_string(),
                    permission: "fs",
                    resource: output_path.to_owned(),
                });
            },
        };

    // Reject if the target path itself already exists as a symlink pointing outside granted roots.
    if let Ok(meta) = fs::symlink_metadata(&resolved)
        && meta.file_type().is_symlink()
    {
        let canonical = match access_canonicalize(&resolved) {
            Ok(canonical) => canonical,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return AuthorizeOutcome::RetryableResolution(CaptureError::from(err));
            },
            Err(err) => return AuthorizeOutcome::Fatal(CaptureError::from(err)),
        };
        if let Err(refusal) = sys
            .access
            .authorize_file_with_paths(&canonical, data_dir, &sys.paths, true)
        {
            return AuthorizeOutcome::Fatal(CaptureError::AccessDenied {
                message: refusal.to_string(),
                permission: "fs",
                resource: output_path.to_owned(),
            });
        }
    }

    if let Err(err) = validate_target_file_type(&resolved) {
        return AuthorizeOutcome::Fatal(err);
    }

    if has_dir_suffix {
        return AuthorizeOutcome::Fatal(CaptureError::InvalidInput(format!(
            "output path `{output_path}` names a directory, not a file"
        )));
    }

    if resolved.to_str().is_none() {
        return AuthorizeOutcome::Fatal(CaptureError::InvalidInput(
            "resolved canonical output path is not valid UTF-8".to_owned(),
        ));
    }

    AuthorizeOutcome::Ok(resolved)
}

/// Authorizes `output_path` against `capabilities.fs.write` and rejects symlink escapes,
/// directory-suffixed paths, non-UTF-8 canonical paths, and non-regular target files.
pub fn authorize_output_path(output_path: &str, sys: &System) -> Result<PathBuf, CaptureError> {
    match authorize_output_path_once(output_path, sys) {
        AuthorizeOutcome::Ok(path) => Ok(path),
        AuthorizeOutcome::RetryableResolution(err) | AuthorizeOutcome::Fatal(err) => Err(err),
    }
}

fn expand_output_path(output_path: &str, sys: &System) -> Option<PathBuf> {
    let data_dir = sys.data_dir.as_deref().unwrap_or_else(|| Path::new(""));
    if output_path.starts_with("${") {
        sys.paths.resolve_root(output_path, data_dir).ok()
    } else {
        Some(PathBuf::from(output_path))
    }
}

fn should_retry_resolution(expanded: &Path) -> bool {
    match fs::symlink_metadata(expanded) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn resolve_retry_parent(output_path: &str, sys: &System) -> Option<PathBuf> {
    let expanded = expand_output_path(output_path, sys)?;
    if !should_retry_resolution(&expanded) {
        return None;
    }
    let parent = expanded.parent().filter(|p| p.is_dir())?;
    let data_dir = sys.data_dir.as_deref().unwrap_or_else(|| Path::new(""));
    sys.access
        .authorize_file_with_paths(parent, data_dir, &sys.paths, true)
        .ok()?;
    Some(parent.to_path_buf())
}

pub(crate) fn authorize_output_path_with_retry(
    output_path: &str,
    sys: &System,
) -> Result<PathBuf, CaptureError> {
    match authorize_output_path_once(output_path, sys) {
        AuthorizeOutcome::Ok(path) => Ok(path),
        AuthorizeOutcome::Fatal(err) => Err(err),
        AuthorizeOutcome::RetryableResolution(first_err) => {
            // A concurrent writer in the same directory may have renamed away a transient file
            // between `symlink_metadata()` and `canonicalize()` inside `nsh-core`. Synchronize
            // with any in-flight write on the resolved parent directory if it exists, then perform
            // one full re-authorization preserving all capability, symlink, and file-type checks.
            if let Some(parent) = resolve_retry_parent(output_path, sys) {
                let dir_key = dir_lock_key(&parent);
                let dir_mutex = get_dir_mutex_for_key(dir_key);
                let _in_process = dir_mutex.lock().unwrap_or_else(|e| e.into_inner());
                let _dir_lock = acquire_dir_write_lock(&parent)?;
                match authorize_output_path_once(output_path, sys) {
                    AuthorizeOutcome::Ok(path) => Ok(path),
                    AuthorizeOutcome::RetryableResolution(err) | AuthorizeOutcome::Fatal(err) => Err(err),
                }
            } else {
                Err(first_err)
            }
        },
    }
}

/// Applies optional cropping, encodes `raw` to `format`, authorizes `output_path`, and writes atomically.
pub fn encode_and_write_frame(
    raw: &RawRgbaFrame,
    region: Option<CaptureRegion>,
    format: CaptureFormat,
    output_path: &str,
    sys: &System,
) -> Result<CaptureFileResult, CaptureError> {
    let pre_authorized = authorize_output_path_with_retry(output_path, sys)?;
    let cropped;
    let target_frame = match region {
        Some(r) => {
            cropped = crop_rgba(raw, r)?;
            &cropped
        },
        None => raw,
    };
    let encoded = encode_frame(target_frame, format)?;
    let canonical_path = atomic_write_authorized(output_path, &pre_authorized, &encoded.bytes, sys)?;
    Ok(CaptureFileResult {
        path: canonical_path,
        width: encoded.width,
        height: encoded.height,
        format,
        bytes_written: encoded.bytes.len() as u64,
    })
}

fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    rgb
}

fn validate_target_file_type(path: &Path) -> Result<(), CaptureError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(CaptureError::from(err)),
    };

    let effective = if meta.file_type().is_symlink() {
        match fs::metadata(path) {
            Ok(target_meta) => target_meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(CaptureError::from(err)),
        }
    } else {
        meta
    };

    if effective.is_file() {
        return Ok(());
    }
    if effective.is_dir() {
        return Err(CaptureError::Io {
            message: format!("output path `{}` is a directory", path.display()),
            code: "EISDIR",
        });
    }
    Err(CaptureError::InvalidInput(format!(
        "output path `{}` is not a regular file",
        path.display()
    )))
}

fn lock_file_with_timeout(file: &fs::File, timeout: Duration, label: &Path) -> Result<(), CaptureError> {
    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 2u64;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(CaptureError::Io {
                        message: format!(
                            "timed out waiting for exclusive directory write lock on `{}`",
                            label.display()
                        ),
                        code: "ETIMEDOUT",
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(Duration::from_millis(sleep_ms).min(remaining));
                sleep_ms = (sleep_ms * 2).min(50);
            },
            Err(TryLockError::Error(err)) => return Err(CaptureError::from(err)),
        }
    }
}

#[cfg(unix)]
struct DirWriteLock {
    _dev_ino_lock: fs::File,
    _dir_fd_lock: Option<fs::File>,
}

#[cfg(target_os = "linux")]
fn is_nfs_filesystem_magic(fs_type: rustix::fs::FsWord) -> bool {
    fs_type == rustix::fs::NFS_SUPER_MAGIC
}

#[cfg(target_os = "linux")]
fn is_nfs_fd(file: &fs::File) -> bool {
    rustix::fs::fstatfs(file)
        .map(|stat| is_nfs_filesystem_magic(stat.f_type))
        .unwrap_or(false)
}

#[cfg(unix)]
fn lock_dir_is_nfs(lock_dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(dir_file) = fs::File::open(lock_dir) {
            return is_nfs_fd(&dir_file);
        }
        rustix::fs::statfs(lock_dir)
            .map(|stat| is_nfs_filesystem_magic(stat.f_type))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = lock_dir;
        false
    }
}

#[cfg(unix)]
fn existing_lock_file_open_flags(lock_dir_is_nfs: bool) -> rustix::fs::OFlags {
    // Linux NFSv4 translates exclusive `flock` into whole-file write locks requiring `FMODE_WRITE`.
    // Keep `O_RDONLY` on local filesystems so cross-UID writers can still lock read-only lock files.
    let access = if lock_dir_is_nfs {
        rustix::fs::OFlags::RDWR
    } else {
        rustix::fs::OFlags::RDONLY
    };
    access | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC
}

#[cfg(unix)]
fn open_existing_regular_lock_file(lock_path: &Path, lock_dir_is_nfs: bool) -> std::io::Result<fs::File> {
    let fd = rustix::fs::openat(
        rustix::fs::CWD,
        lock_path,
        existing_lock_file_open_flags(lock_dir_is_nfs),
        rustix::fs::Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let file = fs::File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("shared lock path `{}` is not a regular file", lock_path.display()),
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn open_shared_unix_lock_file(lock_path: &Path, lock_dir_is_nfs: bool) -> std::io::Result<fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    match open_existing_regular_lock_file(lock_path, lock_dir_is_nfs) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o666)
                .open(lock_path)
            {
                Ok(file) => {
                    // Best-effort override restrictive umask so writers under different UIDs/GIDs
                    // sharing a directory can open the lock file and `flock` it cleanly.
                    let _ = file.set_permissions(fs::Permissions::from_mode(0o666));
                    Ok(file)
                },
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    open_existing_regular_lock_file(lock_path, lock_dir_is_nfs)
                },
                Err(create_err) => Err(create_err),
            }
        },
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn acquire_unix_dev_ino_lock(dir: &Path) -> Result<fs::File, CaptureError> {
    let meta = fs::metadata(dir)?;
    let lock_name = format!("nsh-screen-capture-dir-{:016x}-{:016x}.lock", meta.dev(), meta.ino());
    let shared_tmp = Path::new("/tmp");
    let lock_dir = if shared_tmp.is_dir() {
        shared_tmp.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    let lock_path = lock_dir.join(&lock_name);
    let primary_is_nfs = lock_dir_is_nfs(&lock_dir);
    let lock_file = match open_shared_unix_lock_file(&lock_path, primary_is_nfs) {
        Ok(f) => f,
        Err(err)
            if lock_dir == shared_tmp
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
        {
            let fallback = std::env::temp_dir();
            if fallback == shared_tmp {
                return Err(CaptureError::from(err));
            }
            let fallback_is_nfs = lock_dir_is_nfs(&fallback);
            open_shared_unix_lock_file(&fallback.join(&lock_name), fallback_is_nfs)?
        },
        Err(err) => return Err(CaptureError::from(err)),
    };
    lock_file_with_timeout(&lock_file, DIR_LOCK_TIMEOUT, dir)?;
    Ok(lock_file)
}

#[cfg(unix)]
fn acquire_dir_write_lock(parent: &Path) -> Result<DirWriteLock, CaptureError> {
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    // Always acquire the shared (dev, ino) lock first so readable (`0730` owner) and non-readable
    // (`0730` group / `0300`) writers mutually exclude on the exact same lock inode.
    let dev_ino_lock = acquire_unix_dev_ino_lock(dir)?;
    // When the directory is readable, also acquire the directory FD lock in the same consistent
    // order so external hosts holding `File::open(dir)?.lock()` remain coordinated. On Linux NFS,
    // `flock` is translated to byte-range locks that reject read-only FDs, so skip only this
    // second-layer dir FD lock on NFS while keeping the shared (dev, ino) lock and in-process lock.
    let dir_fd_lock = match fs::File::open(dir) {
        Ok(dir_file) => {
            #[cfg(target_os = "linux")]
            if is_nfs_fd(&dir_file) {
                None
            } else {
                lock_file_with_timeout(&dir_file, DIR_LOCK_TIMEOUT, dir)?;
                Some(dir_file)
            }
            #[cfg(not(target_os = "linux"))]
            {
                lock_file_with_timeout(&dir_file, DIR_LOCK_TIMEOUT, dir)?;
                Some(dir_file)
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => None,
        Err(err) => return Err(CaptureError::from(err)),
    };
    Ok(DirWriteLock {
        _dev_ino_lock: dev_ino_lock,
        _dir_fd_lock: dir_fd_lock,
    })
}

#[cfg(not(unix))]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(any(not(unix), test))]
fn push_unique_candidate(candidates: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dir.as_os_str().is_empty() && !candidates.iter().any(|existing| existing == &dir) {
        candidates.push(dir);
    }
}

#[cfg(any(windows, test))]
fn build_windows_lock_dir_candidates(
    program_data: Option<&OsStr>,
    system_root: Option<&OsStr>,
    temp_dir: PathBuf,
) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(3);
    match program_data {
        Some(pd) if pd.is_empty() || pd.to_str().is_some_and(|s| s.trim().is_empty()) => {},
        Some(pd) => {
            push_unique_candidate(&mut candidates, PathBuf::from(pd).join("nsh-screen-capture-locks"))
        },
        None => push_unique_candidate(
            &mut candidates,
            PathBuf::from(r"C:\ProgramData").join("nsh-screen-capture-locks"),
        ),
    }
    match system_root {
        Some(sr) if sr.is_empty() || sr.to_str().is_some_and(|s| s.trim().is_empty()) => {},
        Some(sr) => push_unique_candidate(
            &mut candidates,
            PathBuf::from(sr).join("Temp").join("nsh-screen-capture-locks"),
        ),
        None => push_unique_candidate(
            &mut candidates,
            PathBuf::from(r"C:\Windows\Temp").join("nsh-screen-capture-locks"),
        ),
    }
    push_unique_candidate(&mut candidates, temp_dir);
    candidates
}

#[cfg(any(not(unix), test))]
fn open_lock_file_in_candidates<F>(
    candidates: &[PathBuf],
    lock_name: &str,
    mut open_lock: F,
) -> std::io::Result<fs::File>
where
    F: FnMut(&Path) -> std::io::Result<fs::File>,
{
    let mut last_fallback_err: Option<std::io::Error> = None;
    for dir in candidates {
        if let Err(err) = fs::create_dir_all(dir) {
            if matches!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) {
                last_fallback_err = Some(err);
                continue;
            }
            return Err(err);
        }
        let lock_path = dir.join(lock_name);
        match open_lock(&lock_path) {
            Ok(file) => return Ok(file),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                last_fallback_err = Some(err);
            },
            Err(err) => return Err(err),
        }
    }
    Err(last_fallback_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no writable lock directory candidate available")
    }))
}

#[cfg(not(unix))]
fn host_lock_dir_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let pd = std::env::var_os("ProgramData");
        let sr = std::env::var_os("SystemRoot");
        build_windows_lock_dir_candidates(pd.as_deref(), sr.as_deref(), std::env::temp_dir())
    }
    #[cfg(not(windows))]
    {
        vec![std::env::temp_dir()]
    }
}

#[cfg(not(unix))]
fn open_existing_non_unix_lock_file(lock_path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    }
    let file = opts.open(lock_path)?;
    let ft = file.metadata()?.file_type();
    if ft.is_symlink() || !ft.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("shared lock path `{}` is not a regular file", lock_path.display()),
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_shared_non_unix_lock_file(lock_path: &Path) -> std::io::Result<fs::File> {
    match open_existing_non_unix_lock_file(lock_path) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(lock_path)
            {
                Ok(file) => Ok(file),
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    open_existing_non_unix_lock_file(lock_path)
                },
                Err(create_err) => Err(create_err),
            }
        },
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn acquire_dir_write_lock(parent: &Path) -> Result<fs::File, CaptureError> {
    let canonical_parent = access_canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let hash = fnv1a_64(canonical_parent.as_os_str().as_encoded_bytes());
    let lock_name = format!("nsh-screen-capture-write-{hash:016x}.lock");
    let candidates = host_lock_dir_candidates();
    let lock_file = open_lock_file_in_candidates(&candidates, &lock_name, open_shared_non_unix_lock_file)?;
    lock_file_with_timeout(&lock_file, DIR_LOCK_TIMEOUT, parent)?;
    Ok(lock_file)
}

#[cfg(windows)]
fn open_pinned_windows_dir(dir: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_TRAVERSE: u32 = 0x0000_0020;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let target = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let handle = OpenOptions::new()
        .access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(target)?;
    // Rust's Windows `File::metadata()` queries `FileAttributeTagInfo` on the opened handle:
    // `is_symlink()` matches name-surrogate reparse points (symlinks, NTFS junctions, mount points)
    // while `is_dir()` still permits cloud/OneDrive folders (`IO_REPARSE_TAG_CLOUD*`).
    let file_type = handle.metadata()?.file_type();
    if file_type.is_symlink() || !file_type.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path `{}` is a reparse point or not a directory", target.display()),
        ));
    }
    Ok(handle)
}

fn candidate_collides_with_target(target_name: Option<&OsStr>, candidate_ascii: &str) -> bool {
    target_name
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(candidate_ascii))
}

#[cfg(unix)]
fn verify_fd_is_directory(fd: &OwnedFd) -> std::io::Result<()> {
    let stat = rustix::fs::fstat(fd).map_err(std::io::Error::from)?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Directory {
        return Err(std::io::Error::from(rustix::io::Errno::NOTDIR));
    }
    Ok(())
}

#[cfg(unix)]
fn open_pinned_dir_at<Fd: std::os::fd::AsFd>(
    dirfd: Fd,
    target: &Path,
    nofollow: bool,
) -> std::io::Result<Option<OwnedFd>> {
    let nofollow_flag = if nofollow {
        rustix::fs::OFlags::NOFOLLOW
    } else {
        rustix::fs::OFlags::empty()
    };
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let fd = rustix::fs::openat(
            dirfd,
            target,
            rustix::fs::OFlags::PATH
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC
                | nofollow_flag,
            rustix::fs::Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        verify_fd_is_directory(&fd)?;
        Ok(Some(fd))
    }
    #[cfg(target_os = "macos")]
    {
        let dir_fd = dirfd.as_fd();
        match rustix::fs::openat(
            dir_fd,
            target,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC
                | nofollow_flag,
            rustix::fs::Mode::empty(),
        ) {
            Ok(fd) => {
                verify_fd_is_directory(&fd)?;
                Ok(Some(fd))
            },
            Err(errno) if std::io::Error::from(errno).kind() == std::io::ErrorKind::PermissionDenied => {
                // Darwin defines `O_EXEC = 0x4000_0000` and `O_SEARCH = O_EXEC | O_DIRECTORY`,
                // allowing directory FD pinning on search-only (`0300`) directories.
                let o_search = rustix::fs::OFlags::from_bits_retain(0x4000_0000)
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC
                    | nofollow_flag;
                match rustix::fs::openat(dir_fd, target, o_search, rustix::fs::Mode::empty()) {
                    Ok(fd) => {
                        verify_fd_is_directory(&fd)?;
                        Ok(Some(fd))
                    },
                    Err(search_errno)
                        if std::io::Error::from(search_errno).kind()
                            == std::io::ErrorKind::PermissionDenied =>
                    {
                        Ok(None)
                    },
                    Err(search_errno) => Err(std::io::Error::from(search_errno)),
                }
            },
            Err(errno) => Err(std::io::Error::from(errno)),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
    {
        match rustix::fs::openat(
            dirfd,
            target,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC
                | nofollow_flag,
            rustix::fs::Mode::empty(),
        ) {
            Ok(fd) => {
                verify_fd_is_directory(&fd)?;
                Ok(Some(fd))
            },
            Err(errno) if std::io::Error::from(errno).kind() == std::io::ErrorKind::PermissionDenied => {
                Ok(None)
            },
            Err(errno) => Err(std::io::Error::from(errno)),
        }
    }
}

#[cfg(unix)]
fn open_pinned_dir(dir: &Path) -> Result<Option<OwnedFd>, CaptureError> {
    let target = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    open_pinned_dir_at(rustix::fs::CWD, target, false).map_err(CaptureError::from)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn pinned_dir_key(dir_fd: &OwnedFd) -> Result<DirLockKey, CaptureError> {
    let stat = rustix::fs::fstat(dir_fd).map_err(|err| CaptureError::from(std::io::Error::from(err)))?;
    Ok(DirLockKey::DeviceInode {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
    })
}

fn create_unique_temp_file(
    parent: &Path,
    #[cfg(unix)] dir_fd: Option<&OwnedFd>,
    target_path: &Path,
) -> Result<(String, fs::File), CaptureError> {
    let pid = std::process::id();
    let target_name = target_path.file_name();
    for attempt in 0..MAX_TMP_CREATE_ATTEMPTS {
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate_name = format!(".nsh-capture.tmp.{pid}.{seq}");
        if candidate_collides_with_target(target_name, &candidate_name) {
            if attempt + 1 < MAX_TMP_CREATE_ATTEMPTS {
                continue;
            }
            return Err(CaptureError::from(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("temporary file candidate `{candidate_name}` collides with target path"),
            )));
        }

        #[cfg(unix)]
        if let Some(fd) = dir_fd {
            let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
            match rustix::fs::openat(
                fd,
                &candidate_name,
                rustix::fs::OFlags::WRONLY
                    | rustix::fs::OFlags::CREATE
                    | rustix::fs::OFlags::EXCL
                    | rustix::fs::OFlags::CLOEXEC,
                mode,
            ) {
                Ok(created_fd) => return Ok((candidate_name, fs::File::from(created_fd))),
                Err(errno) if errno == rustix::io::Errno::EXIST && attempt + 1 < MAX_TMP_CREATE_ATTEMPTS => {
                    continue;
                },
                Err(errno) => return Err(CaptureError::from(std::io::Error::from(errno))),
            }
        }

        let tmp_path = parent.join(&candidate_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((candidate_name, file)),
            Err(err)
                if err.kind() == std::io::ErrorKind::AlreadyExists
                    && attempt + 1 < MAX_TMP_CREATE_ATTEMPTS =>
            {
                continue;
            },
            Err(err) => return Err(CaptureError::from(err)),
        }
    }
    unreachable!("loop always returns on the final attempt")
}

fn cleanup_temp_file(
    parent: &Path,
    #[cfg(unix)] dir_fd: Option<&OwnedFd>,
    locked_key: &DirLockKey,
    tmp_name: &str,
) {
    #[cfg(unix)]
    if let Some(fd) = dir_fd {
        let _ = rustix::fs::unlinkat(fd, tmp_name, rustix::fs::AtFlags::empty());
        return;
    }
    if dir_lock_key(parent) != *locked_key {
        return;
    }
    let _ = fs::remove_file(parent.join(tmp_name));
}

fn rename_temp_to_target(
    parent: &Path,
    #[cfg(unix)] dir_fd: Option<&OwnedFd>,
    tmp_name: &str,
    target_path: &Path,
) -> Result<(), CaptureError> {
    #[cfg(unix)]
    if let Some(fd) = dir_fd {
        let target_name = target_path.file_name().ok_or_else(|| {
            CaptureError::InvalidInput(format!("output path `{}` has no file name", target_path.display()))
        })?;
        return rustix::fs::renameat(fd, tmp_name, fd, target_name)
            .map_err(|err| CaptureError::from(std::io::Error::from(err)));
    }
    fs::rename(parent.join(tmp_name), target_path).map_err(CaptureError::from)
}

enum EnsureParentOutcome {
    Ready,
    Relocated(PathBuf),
}

#[cfg(unix)]
fn open_canonical_ancestor_nofollow(anchor: &Path) -> std::io::Result<Option<OwnedFd>> {
    use std::path::Component;

    let mut cur_fd: Option<OwnedFd> = None;
    for component in anchor.components() {
        match component {
            Component::RootDir => {
                cur_fd = open_pinned_dir_at(rustix::fs::CWD, Path::new("/"), false)?;
                if cur_fd.is_none() {
                    return Ok(None);
                }
            },
            Component::CurDir => {
                if cur_fd.is_none() {
                    cur_fd = open_pinned_dir_at(rustix::fs::CWD, Path::new("."), false)?;
                    if cur_fd.is_none() {
                        return Ok(None);
                    }
                }
            },
            Component::Normal(seg) => {
                let next = match cur_fd.as_ref() {
                    Some(fd) => open_pinned_dir_at(fd, Path::new(seg), true)?,
                    None => open_pinned_dir_at(rustix::fs::CWD, Path::new(seg), true)?,
                };
                if next.is_none() {
                    return Ok(None);
                }
                cur_fd = next;
            },
            Component::ParentDir | Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unexpected non-canonical component in `{}`", anchor.display()),
                ));
            },
        }
    }
    Ok(cur_fd)
}

#[cfg(unix)]
fn ensure_parent_dirs_safely(
    output_path: &str,
    candidate: &Path,
    sys: &System,
) -> Result<EnsureParentOutcome, CaptureError> {
    let target_parent = candidate.parent().ok_or_else(|| {
        CaptureError::InvalidInput(format!("output path `{}` has no parent", candidate.display()))
    })?;
    if target_parent.as_os_str().is_empty() {
        return Ok(EnsureParentOutcome::Ready);
    }

    match fs::symlink_metadata(target_parent) {
        Ok(meta) if meta.file_type().is_dir() => return Ok(EnsureParentOutcome::Ready),
        Ok(meta) if meta.file_type().is_symlink() => {
            let reauth = authorize_output_path(output_path, sys)?;
            if reauth != candidate {
                return Ok(EnsureParentOutcome::Relocated(reauth));
            }
            return Err(CaptureError::InvalidInput(format!(
                "output parent `{}` is a symbolic link",
                target_parent.display()
            )));
        },
        Ok(_) => {
            return Err(CaptureError::from(std::io::Error::from(rustix::io::Errno::NOTDIR)));
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
        Err(err) => return Err(CaptureError::from(err)),
    }

    // Re-authorize before creating any missing ancestor component.
    let pre_verified = authorize_output_path(output_path, sys)?;
    if pre_verified != candidate {
        return Ok(EnsureParentOutcome::Relocated(pre_verified));
    }

    // Walk up using `symlink_metadata` (never following symlinks) to locate the nearest existing
    // ancestor and collect missing relative directory names in top-down order.
    let mut anchor = target_parent.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(&anchor) {
            Ok(meta) if meta.file_type().is_dir() => break,
            Ok(meta) if meta.file_type().is_symlink() => {
                let reauth = authorize_output_path(output_path, sys)?;
                if reauth != candidate {
                    return Ok(EnsureParentOutcome::Relocated(reauth));
                }
                return Err(CaptureError::InvalidInput(format!(
                    "ancestor `{}` is a symbolic link",
                    anchor.display()
                )));
            },
            Ok(_) => {
                return Err(CaptureError::from(std::io::Error::from(rustix::io::Errno::NOTDIR)));
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = anchor.file_name() else {
                    return Err(CaptureError::from(err));
                };
                missing.push(name.to_os_string());
                let Some(parent) = anchor.parent() else {
                    return Err(CaptureError::from(err));
                };
                anchor = parent.to_path_buf();
            },
            Err(err) => return Err(CaptureError::from(err)),
        }
    }
    missing.reverse();
    if missing.is_empty() {
        return Ok(EnsureParentOutcome::Ready);
    }

    // Pin the nearest existing ancestor by walking from root with `O_NOFOLLOW | O_DIRECTORY` on
    // every segment, then verify its inode identity still matches a fresh authorization.
    let mut cur_fd = match open_canonical_ancestor_nofollow(&anchor) {
        Ok(Some(fd)) => fd,
        Ok(None) => {
            return Err(CaptureError::Io {
                message: format!(
                    "unable to pin ancestor directory `{}` without following symlinks",
                    anchor.display()
                ),
                code: "EACCES",
            });
        },
        Err(err) => {
            let reauth = authorize_output_path(output_path, sys)?;
            if reauth != candidate {
                return Ok(EnsureParentOutcome::Relocated(reauth));
            }
            return Err(CaptureError::from(err));
        },
    };

    let anchor_fd_key = pinned_dir_key(&cur_fd)?;
    let post_open = authorize_output_path(output_path, sys)?;
    if post_open != candidate {
        return Ok(EnsureParentOutcome::Relocated(post_open));
    }
    if dir_lock_key(&anchor) != anchor_fd_key {
        return Ok(EnsureParentOutcome::Relocated(post_open));
    }

    let dir_mode = rustix::fs::Mode::RWXU
        | rustix::fs::Mode::RGRP
        | rustix::fs::Mode::XGRP
        | rustix::fs::Mode::ROTH
        | rustix::fs::Mode::XOTH;
    for segment in missing {
        match rustix::fs::mkdirat(&cur_fd, &segment, dir_mode) {
            Ok(()) => {},
            Err(rustix::io::Errno::EXIST) => {},
            Err(errno) => return Err(CaptureError::from(std::io::Error::from(errno))),
        }
        match open_pinned_dir_at(&cur_fd, Path::new(&segment), true) {
            Ok(Some(next_fd)) => cur_fd = next_fd,
            Ok(None) => {
                return Err(CaptureError::Io {
                    message: format!(
                        "unable to pin created directory `{}` without following symlinks",
                        Path::new(&segment).display()
                    ),
                    code: "EACCES",
                });
            },
            Err(err) => {
                let reauth = authorize_output_path(output_path, sys)?;
                if reauth != candidate {
                    return Ok(EnsureParentOutcome::Relocated(reauth));
                }
                return Err(CaptureError::from(err));
            },
        }
    }

    Ok(EnsureParentOutcome::Ready)
}

#[cfg(not(unix))]
fn ensure_parent_dirs_safely(
    output_path: &str,
    candidate: &Path,
    sys: &System,
) -> Result<EnsureParentOutcome, CaptureError> {
    let target_parent = candidate.parent().ok_or_else(|| {
        CaptureError::InvalidInput(format!("output path `{}` has no parent", candidate.display()))
    })?;
    if target_parent.as_os_str().is_empty() {
        return Ok(EnsureParentOutcome::Ready);
    }

    match fs::symlink_metadata(target_parent) {
        Ok(meta) if meta.file_type().is_dir() => return Ok(EnsureParentOutcome::Ready),
        Ok(meta) if meta.file_type().is_symlink() => {
            let reauth = authorize_output_path(output_path, sys)?;
            if reauth != candidate {
                return Ok(EnsureParentOutcome::Relocated(reauth));
            }
            return Err(CaptureError::InvalidInput(format!(
                "output parent `{}` is a symbolic link",
                target_parent.display()
            )));
        },
        Ok(_) => {
            return Err(CaptureError::InvalidInput(format!(
                "output parent `{}` is not a directory",
                target_parent.display()
            )));
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
        Err(err) => return Err(CaptureError::from(err)),
    }

    let pre_verified = authorize_output_path(output_path, sys)?;
    if pre_verified != candidate {
        return Ok(EnsureParentOutcome::Relocated(pre_verified));
    }

    let mut anchor = target_parent.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(&anchor) {
            Ok(meta) if meta.file_type().is_dir() => break,
            Ok(meta) if meta.file_type().is_symlink() => {
                let reauth = authorize_output_path(output_path, sys)?;
                if reauth != candidate {
                    return Ok(EnsureParentOutcome::Relocated(reauth));
                }
                return Err(CaptureError::InvalidInput(format!(
                    "ancestor `{}` is a symbolic link",
                    anchor.display()
                )));
            },
            Ok(_) => {
                return Err(CaptureError::InvalidInput(format!(
                    "ancestor `{}` is not a directory",
                    anchor.display()
                )));
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = anchor.file_name() else {
                    return Err(CaptureError::from(err));
                };
                missing.push(name.to_os_string());
                let Some(parent) = anchor.parent() else {
                    return Err(CaptureError::from(err));
                };
                anchor = parent.to_path_buf();
            },
            Err(err) => return Err(CaptureError::from(err)),
        }
    }
    missing.reverse();

    let mut current = anchor;
    #[cfg(windows)]
    let mut cur_handle = match open_pinned_windows_dir(&current) {
        Ok(h) => h,
        Err(err) => {
            let reauth = authorize_output_path(output_path, sys)?;
            if reauth != candidate {
                return Ok(EnsureParentOutcome::Relocated(reauth));
            }
            return Err(CaptureError::from(err));
        },
    };
    #[cfg(windows)]
    {
        let post_pin = authorize_output_path(output_path, sys)?;
        if post_pin != candidate {
            drop(cur_handle);
            return Ok(EnsureParentOutcome::Relocated(post_pin));
        }
    }

    for segment in missing {
        let reauth = authorize_output_path(output_path, sys)?;
        if reauth != candidate {
            #[cfg(windows)]
            drop(cur_handle);
            return Ok(EnsureParentOutcome::Relocated(reauth));
        }
        current.push(&segment);
        match fs::create_dir(&current) {
            Ok(()) => {},
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {},
            Err(err) => {
                #[cfg(windows)]
                drop(cur_handle);
                return Err(CaptureError::from(err));
            },
        }
        #[cfg(windows)]
        {
            let next_handle = match open_pinned_windows_dir(&current) {
                Ok(h) => h,
                Err(err) => {
                    drop(cur_handle);
                    let reauth_after = authorize_output_path(output_path, sys)?;
                    if reauth_after != candidate {
                        return Ok(EnsureParentOutcome::Relocated(reauth_after));
                    }
                    return Err(CaptureError::from(err));
                },
            };
            let reauth_after = authorize_output_path(output_path, sys)?;
            if reauth_after != candidate {
                drop(next_handle);
                drop(cur_handle);
                return Ok(EnsureParentOutcome::Relocated(reauth_after));
            }
            cur_handle = next_handle;
        }
        #[cfg(not(windows))]
        {
            let meta = fs::symlink_metadata(&current)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                let reauth_after = authorize_output_path(output_path, sys)?;
                if reauth_after != candidate {
                    return Ok(EnsureParentOutcome::Relocated(reauth_after));
                }
                return Err(CaptureError::InvalidInput(format!(
                    "directory component `{}` is not a regular directory",
                    current.display()
                )));
            }
        }
    }

    #[cfg(windows)]
    drop(cur_handle);

    Ok(EnsureParentOutcome::Ready)
}

fn atomic_write_authorized(
    output_path: &str,
    pre_authorized: &Path,
    bytes: &[u8],
    sys: &System,
) -> Result<String, CaptureError> {
    let mut candidate = pre_authorized.to_path_buf();

    for _ in 0..MAX_DIR_RELOCATE_RETRIES {
        match ensure_parent_dirs_safely(output_path, &candidate, sys)? {
            EnsureParentOutcome::Ready => {},
            EnsureParentOutcome::Relocated(next) => {
                candidate = next;
                continue;
            },
        }

        let target_parent = candidate.parent().ok_or_else(|| {
            CaptureError::InvalidInput(format!("output path `{}` has no parent", candidate.display()))
        })?;

        // Serialize temp-file creation through atomic rename/cleanup per parent directory both
        // across threads in this process and across processes without blocking unrelated dirs.
        let locked_key = dir_lock_key(target_parent);
        let dir_mutex = get_dir_mutex_for_key(locked_key.clone());
        let in_process_guard = dir_mutex.lock().unwrap_or_else(|e| e.into_inner());
        let dir_lock = acquire_dir_write_lock(target_parent)?;

        // Re-authorize under the directory lock and verify that the resolved parent directory
        // identity still matches the directory we actually locked.
        let path = authorize_output_path(output_path, sys)?;
        let canonical_path = path
            .to_str()
            .ok_or_else(|| {
                CaptureError::InvalidInput("resolved canonical output path is not valid UTF-8".to_owned())
            })?
            .to_owned();
        let actual_parent = path.parent().ok_or_else(|| {
            CaptureError::InvalidInput(format!("output path `{}` has no parent", path.display()))
        })?;

        let actual_key = dir_lock_key(actual_parent);
        if actual_key != locked_key {
            drop(dir_lock);
            drop(in_process_guard);
            candidate = path;
            continue;
        }

        #[cfg(unix)]
        let pinned_dir = {
            let fd_opt = open_pinned_dir(actual_parent)?;
            if let Some(ref fd) = fd_opt
                && pinned_dir_key(fd)? != locked_key
            {
                drop(fd_opt);
                drop(dir_lock);
                drop(in_process_guard);
                candidate = authorize_output_path(output_path, sys)?;
                continue;
            }
            fd_opt
        };

        #[cfg(windows)]
        let pinned_dir = {
            let handle = match open_pinned_windows_dir(actual_parent) {
                Ok(h) => h,
                Err(err) => {
                    drop(dir_lock);
                    drop(in_process_guard);
                    if let Ok(reauth) = authorize_output_path(output_path, sys)
                        && reauth != path
                    {
                        candidate = reauth;
                        continue;
                    }
                    return Err(CaptureError::from(err));
                },
            };
            let post_pin = match authorize_output_path(output_path, sys) {
                Ok(p) => p,
                Err(err) => {
                    drop(handle);
                    drop(dir_lock);
                    drop(in_process_guard);
                    return Err(err);
                },
            };
            let post_parent = post_pin.parent().ok_or_else(|| {
                CaptureError::InvalidInput(format!("output path `{}` has no parent", post_pin.display()))
            })?;
            if post_pin != path || dir_lock_key(post_parent) != locked_key {
                drop(handle);
                drop(dir_lock);
                drop(in_process_guard);
                candidate = post_pin;
                continue;
            }
            handle
        };

        let (tmp_name, mut file) = create_unique_temp_file(
            actual_parent,
            #[cfg(unix)]
            pinned_dir.as_ref(),
            &path,
        )?;

        let write_res = (|| -> std::io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);

        if let Err(err) = write_res {
            cleanup_temp_file(
                actual_parent,
                #[cfg(unix)]
                pinned_dir.as_ref(),
                &locked_key,
                &tmp_name,
            );
            return Err(CaptureError::from(err));
        }

        // Before committing, verify neither the resolved target path nor its parent directory
        // changed while bytes were written/synced. If either changed, clean up safely (via the
        // pinned directory FD when available, never removing by path after directory rotation)
        // and retry cleanly.
        let commit_path = match authorize_output_path(output_path, sys) {
            Ok(rechecked) => rechecked,
            Err(err) => {
                cleanup_temp_file(
                    actual_parent,
                    #[cfg(unix)]
                    pinned_dir.as_ref(),
                    &locked_key,
                    &tmp_name,
                );
                return Err(err);
            },
        };
        let commit_parent = match commit_path.parent() {
            Some(p) => p,
            None => {
                cleanup_temp_file(
                    actual_parent,
                    #[cfg(unix)]
                    pinned_dir.as_ref(),
                    &locked_key,
                    &tmp_name,
                );
                return Err(CaptureError::InvalidInput(format!(
                    "output path `{}` has no parent",
                    commit_path.display()
                )));
            },
        };
        let parent_changed = dir_lock_key(commit_parent) != locked_key;
        if commit_path != path || parent_changed {
            if !parent_changed {
                cleanup_temp_file(
                    actual_parent,
                    #[cfg(unix)]
                    pinned_dir.as_ref(),
                    &locked_key,
                    &tmp_name,
                );
            } else {
                #[cfg(unix)]
                if let Some(fd) = pinned_dir.as_ref() {
                    let _ = rustix::fs::unlinkat(fd, &tmp_name, rustix::fs::AtFlags::empty());
                }
                #[cfg(windows)]
                {
                    // `pinned_dir` (without `FILE_SHARE_DELETE`) prevents `actual_parent` from being
                    // renamed or replaced, so `actual_parent` still names the original directory.
                    let _ = fs::remove_file(actual_parent.join(&tmp_name));
                }
            }
            #[cfg(any(unix, windows))]
            drop(pinned_dir);
            drop(dir_lock);
            drop(in_process_guard);
            candidate = commit_path;
            continue;
        }

        if let Err(err) = validate_target_file_type(&commit_path) {
            cleanup_temp_file(
                actual_parent,
                #[cfg(unix)]
                pinned_dir.as_ref(),
                &locked_key,
                &tmp_name,
            );
            return Err(err);
        }

        if let Err(err) = rename_temp_to_target(
            actual_parent,
            #[cfg(unix)]
            pinned_dir.as_ref(),
            &tmp_name,
            &commit_path,
        ) {
            cleanup_temp_file(
                actual_parent,
                #[cfg(unix)]
                pinned_dir.as_ref(),
                &locked_key,
                &tmp_name,
            );
            return Err(err);
        }
        #[cfg(windows)]
        drop(pinned_dir);
        return Ok(canonical_path);
    }

    Err(CaptureError::Io {
        message: format!(
            "target path or parent directory for `{output_path}` changed repeatedly during atomic write"
        ),
        code: "EAGAIN",
    })
}

#[cfg(all(test, target_os = "linux"))]
mod linux_fs_tests {
    use super::*;

    #[test]
    fn nfs_magic_classifier_distinguishes_nfs_from_local_filesystems() {
        assert!(is_nfs_filesystem_magic(0x6969 as rustix::fs::FsWord));
        assert!(is_nfs_filesystem_magic(rustix::fs::NFS_SUPER_MAGIC));
        assert!(!is_nfs_filesystem_magic(0x0102_1994 as rustix::fs::FsWord)); // TMPFS_MAGIC
        assert!(!is_nfs_filesystem_magic(0xEF53 as rustix::fs::FsWord)); // EXT4_SUPER_MAGIC

        let local_dir = fs::File::open("/tmp").expect("open /tmp directory");
        assert!(!is_nfs_fd(&local_dir), "/tmp should not be classified as NFS");
        assert!(!lock_dir_is_nfs(Path::new("/tmp")));
    }

    #[test]
    fn lock_file_open_flags_select_rdwr_for_nfs_and_rdonly_for_local() {
        let nfs_flags = existing_lock_file_open_flags(true);
        assert!(nfs_flags.contains(rustix::fs::OFlags::RDWR));
        assert!(nfs_flags.contains(rustix::fs::OFlags::NONBLOCK));
        assert!(nfs_flags.contains(rustix::fs::OFlags::NOFOLLOW));
        assert!(nfs_flags.contains(rustix::fs::OFlags::CLOEXEC));

        let local_flags = existing_lock_file_open_flags(false);
        assert!(!local_flags.contains(rustix::fs::OFlags::RDWR));
        assert!(!local_flags.contains(rustix::fs::OFlags::WRONLY));
        assert!(local_flags.contains(rustix::fs::OFlags::NONBLOCK));
        assert!(local_flags.contains(rustix::fs::OFlags::NOFOLLOW));
        assert!(local_flags.contains(rustix::fs::OFlags::CLOEXEC));
    }

    #[test]
    fn probe_limits_cover_576mib_rgba16_budget_and_keep_default_floor() {
        let max_frame_probe = probe_limits_for_frame(MAX_FRAME_RGBA_BYTES);
        assert_eq!(max_frame_probe.max_alloc, Some(576 * 1024 * 1024));

        let small_frame_probe = probe_limits_for_frame(16 * 16 * 4);
        assert_eq!(small_frame_probe.max_alloc, Limits::default().max_alloc);
    }
}

#[cfg(test)]
mod lock_dir_candidate_tests {
    use super::*;

    #[test]
    fn windows_lock_dir_candidates_filter_empty_deduplicate_and_preserve_priority() {
        let temp = PathBuf::from(r"C:\Users\alice\AppData\Local\Temp");

        let standard = build_windows_lock_dir_candidates(
            Some(OsStr::new(r"D:\ProgramData")),
            Some(OsStr::new(r"D:\Windows")),
            temp.clone(),
        );
        assert_eq!(
            standard,
            vec![
                PathBuf::from(r"D:\ProgramData").join("nsh-screen-capture-locks"),
                PathBuf::from(r"D:\Windows")
                    .join("Temp")
                    .join("nsh-screen-capture-locks"),
                temp.clone(),
            ]
        );

        let empty_envs =
            build_windows_lock_dir_candidates(Some(OsStr::new("")), Some(OsStr::new("   ")), temp.clone());
        assert_eq!(empty_envs, vec![temp.clone()]);

        let unset_envs = build_windows_lock_dir_candidates(None, None, temp.clone());
        assert_eq!(
            unset_envs,
            vec![
                PathBuf::from(r"C:\ProgramData").join("nsh-screen-capture-locks"),
                PathBuf::from(r"C:\Windows\Temp").join("nsh-screen-capture-locks"),
                temp,
            ]
        );

        let dup_temp = PathBuf::from(r"D:\ProgramData").join("nsh-screen-capture-locks");
        let deduped = build_windows_lock_dir_candidates(
            Some(OsStr::new(r"D:\ProgramData")),
            Some(OsStr::new("")),
            dup_temp.clone(),
        );
        assert_eq!(deduped, vec![dup_temp]);
    }

    #[test]
    fn lock_dir_candidate_fallback_skips_unwritable_dir_and_prefers_first_writable() {
        let base = std::env::temp_dir().join(format!(
            "nsh-sc-cand-fallback-{}-{}",
            std::process::id(),
            TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);
        let first_dir = base.join("program_data_locks");
        let fallback_dir = base.join("writable_temp");
        fs::create_dir_all(&first_dir).expect("create first dir");
        fs::create_dir_all(&fallback_dir).expect("create fallback dir");

        let open_new = |path: &Path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
        };

        // Control: when the first candidate is writable, it is chosen without touching fallback.
        let control = open_lock_file_in_candidates(
            &[first_dir.clone(), fallback_dir.clone()],
            "control.lock",
            open_new,
        )
        .expect("writable first candidate must succeed");
        drop(control);
        assert!(first_dir.join("control.lock").is_file());
        assert!(!fallback_dir.join("control.lock").exists());

        // Non-permission errors (e.g. InvalidInput from a reparse point) must not fall back.
        let invalid_err =
            open_lock_file_in_candidates(&[first_dir.clone(), fallback_dir.clone()], "invalid.lock", |_| {
                Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"))
            })
            .expect_err("InvalidInput must not trigger fallback");
        assert_eq!(invalid_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!fallback_dir.join("invalid.lock").exists());

        // Real filesystem PermissionDenied on an existing directory (so `create_dir_all` succeeds
        // while file creation fails with EACCES) must fall back to `fallback_dir`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            struct RestoreDirMode(PathBuf);
            impl Drop for RestoreDirMode {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }

            let ro_dir = base.join("existing_readonly_locks");
            fs::create_dir_all(&ro_dir).expect("create ro_dir");
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0555");
            let _restore = RestoreDirMode(ro_dir.clone());

            // Skip only if running as root where 0555 remains writable.
            if open_new(&ro_dir.join("probe.lock")).is_err() {
                let fallback_file = open_lock_file_in_candidates(
                    &[ro_dir.clone(), fallback_dir.clone()],
                    "fallback.lock",
                    open_new,
                )
                .expect("unwritable existing first candidate must fall back to writable temp");
                drop(fallback_file);
                assert!(!ro_dir.join("fallback.lock").exists());
                assert!(fallback_dir.join("fallback.lock").is_file());
            }
        }

        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(all(test, windows))]
mod windows_pin_tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn pinned_windows_dir_blocks_rename_allows_child_io_and_rejects_junction_and_file() {
        let root = std::env::temp_dir().join(format!(
            "nsh-sc-win-pin-{}-{}",
            std::process::id(),
            TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let pinned = root.join("pinned");
        let renamed = root.join("renamed");
        let target_dir = root.join("target");
        let junction = root.join("junction");
        let regular_file = root.join("regular.txt");

        fs::create_dir_all(&pinned).expect("create pinned dir");
        fs::create_dir_all(&target_dir).expect("create junction target dir");
        fs::write(&regular_file, b"file").expect("seed regular file");

        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target_dir)
            .status()
            .expect("create NTFS junction");
        assert!(status.success(), "mklink /J must succeed");

        let handle = open_pinned_windows_dir(&pinned).expect("pin real directory");
        assert!(
            fs::rename(&pinned, &renamed).is_err(),
            "renaming a pinned directory must fail while handle is held"
        );
        let child_file = pinned.join("child.txt");
        fs::write(&child_file, b"concurrent-write").expect("child creation/write must succeed while pinned");
        assert_eq!(fs::read(&child_file).expect("read child"), b"concurrent-write");

        drop(handle);
        fs::rename(&pinned, &renamed).expect("renaming must succeed once pin handle is released");

        let file_err = open_pinned_windows_dir(&regular_file).expect_err("regular file must be rejected");
        assert_eq!(file_err.kind(), std::io::ErrorKind::InvalidInput);

        let junction_err = open_pinned_windows_dir(&junction).expect_err("NTFS junction must be rejected");
        assert_eq!(junction_err.kind(), std::io::ErrorKind::InvalidInput);

        let _ = fs::remove_dir_all(&root);
    }
}
