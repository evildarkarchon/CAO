//! Single-pass Mod Root inventory scanning for Archive Finalization.
//!
//! Reads a Mod Root's top-level entries once to collect recognized plugins,
//! existing Archives, and `CaseTwinNames` groups under one consistent set of
//! symlink, non-Unicode, leading-dot, error, and cancellation rules.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use cao_archive_rules::{ArchiveName, ArchiveRules, NameKind};
use cao_winfs::{OrdinalIgnoreCase, is_reparse_point};

/// The top-level plugins, existing Archives, and case-twin filename groups
/// discovered in one Mod Root.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ModRootInventory {
    pub plugins: Vec<ArchiveName>,
    pub archives: Vec<ArchiveName>,
    /// Groups of two or more recognized on-disk plugin/Archive filenames that
    /// differ only in Windows ordinal case; each group is sorted ordinally and
    /// groups are ordered by their ordinal-ignore-case key.
    pub case_twins: Vec<Vec<String>>,
}

/// Why scanning one Mod Root stopped before completing.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ModRootScanStop {
    /// Cancellation was observed before or between directory entries.
    Cancelled,
    /// The Mod Root could not be listed, or a matching plugin/Archive entry's
    /// metadata could not be inspected.
    Failed(String),
}

/// Scans `root` directly (not recursively) in a single `read_dir` pass under
/// `rules`, returning its recognized plugins, existing Archives, and
/// `CaseTwinNames` groups.
pub(super) fn scan_mod_root(
    root: &Path,
    rules: &ArchiveRules,
    cancelled: &dyn Fn() -> bool,
) -> Result<ModRootInventory, ModRootScanStop> {
    if cancelled() {
        return Err(ModRootScanStop::Cancelled);
    }
    let listing_error = |error: std::io::Error| {
        ModRootScanStop::Failed(format!("Cannot list `{}`: {error}", root.display()))
    };
    let mut entries = std::fs::read_dir(root).map_err(listing_error)?;
    let mut plugins = Vec::new();
    let mut archives = Vec::new();
    let mut twin_groups: BTreeMap<OrdinalIgnoreCase<String>, Vec<String>> = BTreeMap::new();

    loop {
        if cancelled() {
            return Err(ModRootScanStop::Cancelled);
        }
        let Some(entry) = entries.next() else {
            break;
        };
        let entry = entry.map_err(listing_error)?;
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        let Some(parsed) = ArchiveName::parse(&path, rules) else {
            continue;
        };
        let metadata = entry.metadata().map_err(|error| {
            ModRootScanStop::Failed(format!("Cannot inspect `{}`: {error}", path.display()))
        })?;
        let is_file = if metadata.is_symlink() || is_reparse_point(&metadata) {
            match std::fs::metadata(&path) {
                Ok(target) => target.is_file(),
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => {
                    return Err(ModRootScanStop::Failed(format!(
                        "Cannot inspect `{}`: {error}",
                        path.display()
                    )));
                }
            }
        } else {
            metadata.is_file()
        };
        if !is_file {
            continue;
        }
        twin_groups
            .entry(OrdinalIgnoreCase(file_name.clone()))
            .or_default()
            .push(file_name);
        match parsed.kind {
            NameKind::Plugin => plugins.push(parsed),
            NameKind::Archive => archives.push(parsed),
        }
    }

    let case_twins = twin_groups
        .into_values()
        .filter(|names| names.len() > 1)
        .map(|mut names| {
            names.sort();
            names
        })
        .collect();

    Ok(ModRootInventory {
        plugins,
        archives,
        case_twins,
    })
}
