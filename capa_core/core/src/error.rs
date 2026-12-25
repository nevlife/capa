/// One to one with C++ `capa::ErrorKind`, and with the C ABI's `capa_status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The caller's input is wrong.
    InvalidArgument,
    /// A chain file, a preflight or a read-back refused it.
    Failed,
    /// The kernel refused it; `code` is the errno.
    System,
}

/// C++ `capa::Error`: `what` is the whole message, the errno text included for `System`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub what: String,
    pub code: i32,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn invalid(what: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::InvalidArgument,
            what: what.into(),
            code: 0,
        }
    }

    pub fn failed(what: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Failed,
            what: what.into(),
            code: 0,
        }
    }

    pub fn system(code: i32, what: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::System,
            what: what.into(),
            code,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.what)
    }
}

impl std::error::Error for Error {}
