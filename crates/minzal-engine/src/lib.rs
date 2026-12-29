//! The download engine: moves one file from a server to disk.
//!
//! See `docs/ARCHITECTURE.md` for the reasoning. The short version:
//! [`plan`] and [`tuner`] decide, [`source`] and [`writer`] do, and
//! [`transfer`] connects them.

pub mod checksum;
mod error;
mod ftp;
pub mod hls;
mod limiter;
pub mod naming;
mod net;
pub mod plan;
mod ranges;
mod source;
mod transfer;
mod tuner;
mod writer;

pub use error::{Error, Reaction, Result, format_size};
pub use limiter::Limiter;
pub use net::{Net, Proxy};
pub use plan::SegmentView;
pub use ranges::RangeSet;
pub use source::{Body, Identity, Meta, Opened, RequestOptions, Source, USER_AGENT};
pub use transfer::{Control, Job, Observer, Outcome, Progress, ResumeState, Snapshot, fetch, fetch_part, probe, run};
pub use writer::{free_space, make_sparse};

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Credentials {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keeps passwords out of logs.
        write!(f, "Credentials({}, ***)", self.user)
    }
}
