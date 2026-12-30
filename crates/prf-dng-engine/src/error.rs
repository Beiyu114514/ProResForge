//! Typed error categories for the strip-fused DNG -> ProRes engine.
//!
//! Crucially distinguishes [`EngineError::Unsupported`] (a valid DNG or requested
//! configuration outside the fast path, where C++ must seamlessly fall back to
//! LibRaw + FFmpeg) from [`EngineError::Invalid`] (corrupt input or invalid args).

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// Valid DNG/config outside the Rust fast path; caller should fall back to LibRaw + FFmpeg.
    Unsupported(String),
    /// Corrupt/truncated DNG payload or invalid API argument.
    Invalid(String),
    /// Out-of-memory or buffer size limit exceeded.
    NoMem(String),
}

impl EngineError {
    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::Unsupported(msg.into())
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }

    pub fn nomem(msg: impl Into<String>) -> Self {
        Self::NoMem(msg.into())
    }

    /// Maps to `PrfRsStatus` C ABI return codes.
    pub fn ffi_code(&self) -> i32 {
        match self {
            Self::Unsupported(_) => 1,
            Self::Invalid(_) => 2,
            Self::NoMem(_) => 3,
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(s) => write!(f, "unsupported: {s}"),
            Self::Invalid(s) => write!(f, "invalid: {s}"),
            Self::NoMem(s) => write!(f, "nomem: {s}"),
        }
    }
}

impl std::error::Error for EngineError {}

pub type Result<T> = std::result::Result<T, EngineError>;
