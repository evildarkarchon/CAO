//! Archive container reading and writing for Cathedral Assets Optimizer.
//!
//! Wraps the `ba2` crate to inspect, extract, and write BSA and BA2 containers
//! planned by `cao-archive-rules`.

mod error;
mod read;
mod write;

pub use error::ArchiveError;
pub use read::{ArchiveFormat, ArchiveHeader, ArchivedAsset, Fo4Container, ReadArchive};
pub use write::{write_archive, write_archive_into};
