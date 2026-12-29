//! Error types for `nsh-screen-capture` with stable NSH/Node error codes.

use std::fmt;

use nsh_core::element::{JsError, codes, io_code};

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
            Self::AccessDenied { .. } => codes::ACCESS_DENIED,
            Self::InvalidInput(_) => "EINVAL",
            Self::Unavailable(_) => codes::UNAVAILABLE,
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

impl From<std::io::Error> for CaptureError {
    fn from(error: std::io::Error) -> Self {
        let code = io_code(&error).unwrap_or("EIO");
        Self::Io {
            message: error.to_string(),
            code,
        }
    }
}

impl From<CaptureError> for JsError {
    fn from(error: CaptureError) -> Self {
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
