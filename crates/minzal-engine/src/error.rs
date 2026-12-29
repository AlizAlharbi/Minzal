use std::time::Duration;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Messages are shown to the user as they are, so they say what happened and
/// what to do.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("This link is not valid: {0}")]
    BadUrl(String),
    #[error("{}", describe_status(*.0))]
    Status(u16),
    #[error("The site asks for a user name and password")]
    AuthRequired,
    #[error("The server is busy and refused another connection")]
    Busy { retry_after: Option<Duration> },
    #[error("Connection problem: {0}")]
    Network(String),
    #[error("The server stopped sending data")]
    Stalled,
    #[error("The server sent something unexpected: {0}")]
    Protocol(String),
    #[error("The file changed on the server since this download began. Restart it to get the new version")]
    Changed,
    #[error("This server cannot resume downloads")]
    NoRanges,
    #[error("Could not write to disk: {0}")]
    Disk(String),
    #[error("Not enough disk space: {} needed, {} free", format_size(*needed), format_size(*free))]
    DiskFull { needed: u64, free: u64 },
    #[error("The file does not match its checksum and may be damaged")]
    Checksum { expected: String, actual: String },
    #[error("This video is copy-protected and cannot be downloaded")]
    Protected,
    #[error("Paused")]
    Cancelled,
}

/// What to do about an error on one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaction {
    /// Try again after a short wait.
    Retry,
    /// Use fewer connections, then try again.
    SlowDown,
    /// Stop the whole download.
    GiveUp,
}

impl Error {
    pub fn reaction(&self) -> Reaction {
        match self {
            Error::Busy { .. } => Reaction::SlowDown,
            Error::Network(_) | Error::Stalled | Error::Protocol(_) => Reaction::Retry,
            Error::Status(500..=599 | 408 | 425) => Reaction::Retry,
            _ => Reaction::GiveUp,
        }
    }

    pub(crate) fn disk(e: std::io::Error) -> Self {
        Error::Disk(e.to_string())
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // The innermost cause is the useful part.
        let mut cause: &dyn std::error::Error = &e;
        let mut looking_up = false;
        while let Some(next) = cause.source() {
            cause = next;
            looking_up |= cause.to_string().contains("dns error");
        }
        if looking_up {
            return Error::Network("the address was not found, or there is no internet".into());
        }
        // The system says these at length, and in its own language.
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            match io.kind() {
                ConnectionRefused | HostUnreachable | NetworkUnreachable | NetworkDown | TimedOut => {
                    return Error::Network("the server cannot be reached".into());
                }
                ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof => {
                    return Error::Network("the connection broke off".into());
                }
                _ => {}
            }
        }
        if e.is_timeout() {
            return Error::Network("the server does not answer".into());
        }
        if e.is_builder() {
            return Error::BadUrl(cause.to_string());
        }
        Error::Network(cause.to_string())
    }
}

fn describe_status(code: u16) -> String {
    match code {
        403 => "The server refused access (403). The link may have expired".into(),
        404 | 410 => format!("The file is no longer there ({code})"),
        500..=599 => format!("The server has a problem ({code})"),
        _ => format!("The server answered with error {code}"),
    }
}

/// `1536` becomes "1.5 KB".
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    // 999.95 would be shown as "1000.0".
    while value >= 999.95 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    match value {
        _ if unit == 0 => format!("{bytes} B"),
        v if v < 9.995 => format!("{v:.2} {}", UNITS[unit]),
        v if v < 99.95 => format!("{v:.1} {}", UNITS[unit]),
        v => format!("{v:.0} {}", UNITS[unit]),
    }
}
