//! Purely in-process Archive Rules for Cathedral Assets Optimizer.
//!
//! Per-game Archive tables, Dummy Plugins, file-type classification, plugin and
//! Archive naming, and split/merge Archive planning. This is a pure leaf crate
//! with no filesystem or container I/O; Archive Finalization in `cao-core`
//! scans Mod Roots and `cao-optimizers` reads and writes Archive containers
//! using these rules.

mod data;
mod error;
mod name;
mod settings;

pub use data::{ArchiveData, ArchiveType, MergeSettings, PackSource, SplitArchives};
pub use error::ArchiveRulesError;
pub use name::{ArchiveName, NameKind};
pub use settings::{AllowedPath, ArchiveRules, ArchiveVersion, FileType, Game, file_type};
