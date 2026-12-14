//! `vortex-archive`: a file archive stored as a single Vortex table.
//!
//! Every archive has the same four column schema (see [`schema`]), and every column is written
//! with a fixed, hand-picked encoding (see [`strategy`]) rather than the sampling compressor.

pub mod create;
pub mod read;
pub mod schema;
pub mod strategy;

pub use create::CreateSummary;
pub use create::create;
pub use read::Archive;
pub use read::ExtractSummary;
pub use strategy::ArchiveOptions;
use vortex::VortexSessionDefault;
use vortex::io::session::RuntimeSessionExt;
use vortex::session::VortexSession;

/// A Vortex session bound to the current Tokio runtime.
pub fn session() -> VortexSession {
    VortexSession::default().with_tokio()
}
