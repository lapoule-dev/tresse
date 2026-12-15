use core::fmt;

/// Decoding and encoding errors. Receivers drop the packet silently on any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The input ended before the structure did.
    Truncated,
    /// The output buffer is too small.
    BufferTooSmall,
    /// The version nibble is not [`crate::VERSION`].
    BadVersion(u8),
    /// The packet kind nibble is unknown, or not valid where it was found.
    BadKind(u8),
    /// The class value is unknown.
    BadClass(u8),
    /// A field holds a value outside its allowed range.
    InvalidField(&'static str),
    /// A frame body is longer than a frame can carry.
    FrameTooLong,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated => f.write_str("input truncated"),
            Error::BufferTooSmall => f.write_str("output buffer too small"),
            Error::BadVersion(v) => write!(f, "unsupported version {v}"),
            Error::BadKind(k) => write!(f, "invalid packet kind {k}"),
            Error::BadClass(c) => write!(f, "invalid class {c}"),
            Error::InvalidField(name) => write!(f, "invalid field {name}"),
            Error::FrameTooLong => f.write_str("frame body too long"),
        }
    }
}

impl core::error::Error for Error {}
