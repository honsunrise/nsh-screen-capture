//! Error types for `libscreencap` with stable machine-readable error codes.

use std::fmt;

/// Stable error code for capability or permission denials.
pub const ERR_ACCESS_DENIED: &str = "ERR_ACCESS_DENIED";
/// Stable error code when no capture backend or platform feature is available.
pub const ERR_FEATURE_UNAVAILABLE_ON_PLATFORM: &str = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
/// Stable error code for timed-out operations.
pub const ERR_TIMED_OUT: &str = "ETIMEDOUT";

/// Error returned by screen capture and image pipeline operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    /// Filesystem write or screen capture permission denied.
    AccessDenied {
        /// Human-readable reason.
        message: String,
        /// Permission category (`"fs"` or `"screenCapture"`).
        permission: &'static str,
        /// Associated path or source identifier.
        resource: String,
    },
    /// Invalid capture options, source identifier, region bounds, or buffer length.
    InvalidInput(String),
    /// No capture backend or desktop portal session is available on this host/platform.
    Unavailable(String),
    /// User cancelled the interactive capture picker or portal prompt.
    Cancelled(String),
    /// Image encoding or decoding failure.
    Encode(String),
    /// Underlying filesystem or OS backend error.
    Io {
        /// Human-readable message.
        message: String,
        /// Node-compatible error code.
        code: &'static str,
    },
}

impl CaptureError {
    /// Returns the stable error code associated with this error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::AccessDenied { .. } => ERR_ACCESS_DENIED,
            Self::InvalidInput(_) => "EINVAL",
            Self::Unavailable(_) => ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,
            Self::Cancelled(_) => "ECANCELED",
            Self::Encode(_) => "EIO",
            Self::Io { code, .. } => code,
        }
    }
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied { message, .. }
            | Self::InvalidInput(message)
            | Self::Unavailable(message)
            | Self::Cancelled(message)
            | Self::Encode(message)
            | Self::Io { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for CaptureError {}

#[cfg(not(feature = "nsh"))]
fn io_error_code(error: &std::io::Error) -> &'static str {
    use std::io::ErrorKind as K;

    match error.kind() {
        K::NotFound => "ENOENT",
        K::PermissionDenied => "EACCES",
        K::AlreadyExists => "EEXIST",
        K::NotADirectory => "ENOTDIR",
        K::IsADirectory => "EISDIR",
        K::DirectoryNotEmpty => "ENOTEMPTY",
        K::InvalidFilename => "ENAMETOOLONG",
        K::ReadOnlyFilesystem => "EROFS",
        K::CrossesDevices => "EXDEV",
        K::StorageFull => "ENOSPC",
        K::QuotaExceeded => "EDQUOT",
        K::FileTooLarge => "EFBIG",
        K::ResourceBusy => "EBUSY",
        K::ExecutableFileBusy => "ETXTBSY",
        K::Deadlock => "EDEADLK",
        K::TooManyLinks => "EMLINK",
        K::ArgumentListTooLong => "E2BIG",
        K::Interrupted => "EINTR",
        K::WouldBlock => "EAGAIN",
        K::TimedOut => ERR_TIMED_OUT,
        K::BrokenPipe => "EPIPE",
        K::ConnectionRefused => "ECONNREFUSED",
        K::ConnectionReset => "ECONNRESET",
        K::ConnectionAborted => "ECONNABORTED",
        K::NotConnected => "ENOTCONN",
        K::AddrInUse => "EADDRINUSE",
        K::AddrNotAvailable => "EADDRNOTAVAIL",
        K::HostUnreachable => "EHOSTUNREACH",
        K::NetworkUnreachable => "ENETUNREACH",
        K::NetworkDown => "ENETDOWN",
        K::InvalidInput => "EINVAL",
        K::Unsupported => "ENOTSUP",
        K::OutOfMemory => "ENOMEM",
        _ => "EIO",
    }
}

impl From<std::io::Error> for CaptureError {
    fn from(error: std::io::Error) -> Self {
        #[cfg(feature = "nsh")]
        let code = nsh_core::element::io_code(&error).unwrap_or("EIO");
        #[cfg(not(feature = "nsh"))]
        let code = io_error_code(&error);
        Self::Io {
            message: error.to_string(),
            code,
        }
    }
}

#[cfg(feature = "nsh")]
impl From<CaptureError> for nsh_core::element::JsError {
    fn from(error: CaptureError) -> Self {
        use nsh_core::element::{JsError, codes};

        match error {
            CaptureError::AccessDenied {
                message,
                permission,
                resource,
            } => JsError::access_denied(message, permission, resource),
            CaptureError::InvalidInput(message) => JsError::Type(message).with_code("EINVAL"),
            CaptureError::Unavailable(message) => JsError::Error(message).with_code(codes::UNAVAILABLE),
            CaptureError::Cancelled(message) => JsError::Error(message).with_code("ECANCELED"),
            CaptureError::Encode(message) => JsError::Error(message).with_code("EIO"),
            CaptureError::Io { message, code } => JsError::Error(message).with_code(code),
        }
    }
}
