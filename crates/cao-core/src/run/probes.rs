//! The archive reader and writer, and the volume probe.
//!
//! These seams are declared here so `cao-core` never depends on `ba2` or on a
//! filesystem-space API. Archive discovery, extraction and the Capacity Check
//! consume them, Archive Finalization adds the writer, and `cao-optimizers`
//! implements them all.

use std::io::Write;
use std::path::Path;

use cao_archive_rules::ArchiveData;

use crate::Error;

/// One raw entry of an Archive's manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// The entry's game path exactly as the Archive spells it, unsanitized, so
    /// discovery can reject an Unsafe Game Path before extraction.
    pub name: String,
    /// The entry's decompressed size in bytes, including any header extraction
    /// reconstructs (such as a DX10 texture's DDS header).
    pub decompressed_size: u64,
}

/// Reads Archives without `cao-core` depending on the archive library.
///
/// The Run Toolset carries it to Archive discovery, extraction and
/// finalization verification.
///
/// On Windows an open memory map stops its file from being deleted, so when
/// an Archive's handles and maps are released is part of the contract:
/// [`Self::list_entries`] releases everything before it returns, while
/// [`Self::extract_entry`] may keep its Archive open for the next entry until
/// [`Self::release`]. Archive extraction calls `release` at the end of every
/// attempt, before the source Archive can be removed or renamed.
pub trait ArchiveReader: Send + Sync {
    /// Lists every entry without extracting or decompressing it, holding
    /// nothing open afterwards.
    fn list_entries(&self, archive: &Path) -> Result<Vec<ArchiveEntry>, Error>;

    /// Writes one entry's decompressed bytes into `out`, which the caller
    /// opened exclusively under Temporary Ownership, buffers, flushes on
    /// success, and closes before returning.
    fn extract_entry(&self, archive: &Path, entry: &str, out: &mut dyn Write) -> Result<(), Error>;

    /// Drops every Archive this reader still holds open, so each can be
    /// renamed or deleted. The default holds nothing, so does nothing.
    fn release(&self) {}
}

/// Answers the Capacity Check's two questions about a Mod Root's volume: the
/// bytes available to the caller there, and which volume it is, so the check
/// groups roots by volume.
///
/// Either answer may be unknown. A probe that panics gives an unknown answer
/// too: the Capacity Check contains it.
pub trait VolumeProbe: Send + Sync {
    /// The available bytes, or `None` when capacity is unknown. Unknown is not
    /// unlimited, but it never fails a Capacity Check.
    fn available_bytes(&self, root: &Path) -> Option<u64>;

    /// An opaque volume identity, or `None` when unknown; an unknown root may
    /// share any other root's volume, which keeps the check conservative.
    fn volume_identity(&self, root: &Path) -> Option<String>;
}

/// Writes planned Archives without `cao-core` depending on the archive library.
///
/// Archive Rules (classification, naming, splitting and merging) live in
/// `cao-archive-rules` and run directly in `cao-core`; this seam performs only
/// the container I/O for one already-planned [`ArchiveData`].
pub trait ArchiveWriter: Send + Sync {
    /// Writes `archive`, whose files live beneath `root`, into `out`, which
    /// the caller opened exclusively under Temporary Ownership, buffers,
    /// flushes on success, and closes before returning. Every source handle
    /// and mapping is released before this returns.
    ///
    /// `archive_path` is the planned logical output Archive path for error
    /// reporting only; implementations must not open or write to it directly.
    ///
    /// `cancelled` may be asked from several threads at once, as often as the
    /// writer likes; once it answers yes the writer should stop reading
    /// sources and return [`Error::Cancelled`] without writing anything more.
    ///
    /// # Errors
    /// A source cannot be read or compressed, or the Archive cannot be
    /// written. [`Error::Cancelled`] when `cancelled` stopped the write; any
    /// staged bytes are abandoned unpublished.
    fn write(
        &self,
        archive: &ArchiveData,
        compress: bool,
        root: &Path,
        archive_path: &Path,
        out: &mut dyn Write,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), Error>;
}
