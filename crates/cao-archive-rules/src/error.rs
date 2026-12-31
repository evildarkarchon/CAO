//! Pure in-process Archive planning errors.

use std::path::PathBuf;

/// Why Archive planning failed.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveRulesError {
    /// One file is too large for even an Archive of its own under its game's
    /// Archive Size Cap ([`crate::ArchiveRules::size_cap`], 2 GiB for TES5 and
    /// SSE), so no Archive the game can load may hold it. A file past only the
    /// Archive Limit is never this: it is packed alone.
    #[error(
        "`{}` is {size} bytes, too large for an Archive within its game's {cap}-byte Archive Size Cap",
        path.display()
    )]
    AssetTooLarge { path: PathBuf, size: u64, cap: u64 },
}
