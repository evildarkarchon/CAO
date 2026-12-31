//! Plugin and Archive names: parsing a name into its stem, counter and suffix,
//! and rendering it back.

use std::path::{Path, PathBuf};

use crate::error::ArchiveRulesError;
use crate::settings::ArchiveRules;

/// What separates a name from its suffix: `Name - Textures`.
const SUFFIX_SEPARATOR: &str = " - ";

/// Which names an [`ArchiveName`] parses: plugins or Archives.
///
/// [`ArchiveName`]'s derived ordering compares this field last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NameKind {
    /// A plugin, matched against the game's plugin extensions.
    Plugin,
    /// An Archive, matched against the game's Archive extension.
    Archive,
}

/// A plugin or Archive name split into its parts.
///
/// `Foo2 - Textures.bsa` is `dir`, name `Foo`, counter 2, suffix `Textures`,
/// and extension `.bsa`. The derived ordering compares the fields in
/// declaration order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArchiveName {
    /// The directory holding the file.
    pub dir: PathBuf,
    /// The stem without its counter and suffix. An all-digit stem is all name.
    pub name: String,
    /// The game's suffix the stem ended with, or empty.
    pub suffix: String,
    /// The extension, with its dot, spelled as on disk: `.ESP` stays `.ESP`.
    pub ext: String,
    /// The trailing number of the stem, if any.
    pub counter: Option<u32>,
    /// Whether this names a plugin or an Archive.
    pub kind: NameKind,
}

impl ArchiveName {
    /// Parses `path` as a plugin or Archive name under `rules`, or `None` when
    /// its extension is neither one of the game's plugin extensions nor its
    /// Archive extension, or when its file name is missing, a leading-dot name
    /// (`.esp`, `.bsa`), or not Unicode.
    ///
    /// Extensions match ignoring ASCII case, as Windows and the games do: mods
    /// ship `Foo.ESP` and `Foo.BSA`. [`ArchiveName::ext`] keeps the spelling
    /// on disk, so [`ArchiveName::full_path`] still names the file that was
    /// parsed. Plugin extensions are checked first ([`NameKind::Plugin`]),
    /// then the game's Archive extension ([`NameKind::Archive`]).
    ///
    /// Parsing strips trailing digits as a counter, then strips the text after
    /// the last ` - ` when it matches one of the game's suffixes, then tries
    /// trailing digits again if no counter was found yet. This never touches
    /// the filesystem.
    pub fn parse(path: &Path, rules: &ArchiveRules) -> Option<Self> {
        let file_name = path.file_name()?.to_str()?;
        let (stem, ext) = split_file_name(file_name);
        let kind = if rules
            .plugin_extensions
            .iter()
            .any(|known| known.eq_ignore_ascii_case(ext))
        {
            NameKind::Plugin
        } else if rules.extension.eq_ignore_ascii_case(ext) {
            NameKind::Archive
        } else {
            return None;
        };
        Some(Self::from_parts(path, stem, ext, rules, kind))
    }

    /// Parses `path` as a name of `kind` under `rules`, or `None` when its
    /// extension is not one of the game's, or its file name is missing or not
    /// Unicode.
    ///
    /// Extensions match ignoring ASCII case, as Windows and the games do: mods
    /// ship `Foo.ESP` and `Foo.BSA`. [`ArchiveName::ext`] keeps the spelling
    /// on disk, so [`ArchiveName::full_path`] still names the file that was
    /// parsed.
    ///
    /// Parsing strips trailing digits as a counter, then strips the text after
    /// the last ` - ` when it matches one of the game's suffixes, then tries
    /// trailing digits again if no counter was found yet. This never touches
    /// the filesystem; [`list_plugins`] and [`list_archives`] skip
    /// directories.
    pub fn make(path: &Path, rules: &ArchiveRules, kind: NameKind) -> Option<Self> {
        let file_name = path.file_name()?.to_str()?;
        let (stem, ext) = split_file_name(file_name);
        let known = match kind {
            NameKind::Plugin => rules
                .plugin_extensions
                .iter()
                .any(|known| known.eq_ignore_ascii_case(ext)),
            NameKind::Archive => rules.extension.eq_ignore_ascii_case(ext),
        };
        if !known {
            return None;
        }
        Some(Self::from_parts(path, stem, ext, rules, kind))
    }

    fn from_parts(
        path: &Path,
        stem: &str,
        ext: &str,
        rules: &ArchiveRules,
        kind: NameKind,
    ) -> Self {
        let mut name = stem.to_owned();
        let mut counter = eat_digits(&mut name);
        let suffix = eat_suffix(&mut name, rules);
        if counter.is_none() {
            counter = eat_digits(&mut name);
        }
        Self {
            dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
            name,
            suffix,
            ext: ext.to_owned(),
            counter,
            kind,
        }
    }

    /// The stem this name renders as: name, then counter, then ` - ` and the
    /// suffix when there is one. `Foo - Textures2` therefore renders as
    /// `Foo2 - Textures`, and a counter loses any leading zeros.
    pub fn full_name(&self) -> String {
        let mut full = self.name.clone();
        if let Some(counter) = self.counter {
            full.push_str(&counter.to_string());
        }
        if !self.suffix.is_empty() {
            full.push_str(SUFFIX_SEPARATOR);
            full.push_str(&self.suffix);
        }
        full
    }

    /// The path this name renders as: [`ArchiveName::full_name`] plus the
    /// extension, in [`ArchiveName::dir`].
    pub fn full_path(&self) -> PathBuf {
        self.dir.join(self.full_name() + &self.ext)
    }
}

/// Lists the plugins directly in `dir` (not recursively) under `rules`, in
/// directory order.
///
/// # Errors
///
/// [`ArchiveRulesError::Io`] when `dir` cannot be listed, and
/// [`ArchiveRulesError::NonUnicodeName`] for any non-directory entry whose
/// name is not Unicode.
pub fn list_plugins(
    dir: &Path,
    rules: &ArchiveRules,
) -> Result<Vec<ArchiveName>, ArchiveRulesError> {
    list(dir, rules, NameKind::Plugin)
}

/// Lists the Archives directly in `dir` (not recursively) under `rules`, in
/// directory order.
///
/// # Errors
///
/// As [`list_plugins`].
pub fn list_archives(
    dir: &Path,
    rules: &ArchiveRules,
) -> Result<Vec<ArchiveName>, ArchiveRulesError> {
    list(dir, rules, NameKind::Archive)
}

/// Lists the non-directory entries of `dir` that parse as names of `kind`.
fn list(
    dir: &Path,
    rules: &ArchiveRules,
    kind: NameKind,
) -> Result<Vec<ArchiveName>, ArchiveRulesError> {
    let io_error = |source| ArchiveRulesError::Io {
        path: dir.to_path_buf(),
        source,
    };
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(io_error)? {
        let path = entry.map_err(io_error)?.path();
        // `is_dir` follows links; a broken link is not a directory and is
        // parsed like a file. Directories are skipped before checking Unicode.
        if path.is_dir() {
            continue;
        }
        if path.file_name().and_then(|name| name.to_str()).is_none() {
            return Err(ArchiveRulesError::NonUnicodeName { path });
        }
        if let Some(name) = ArchiveName::make(&path, rules, kind) {
            names.push(name);
        }
    }
    Ok(names)
}

/// Moves the trailing ASCII digits of `name` into the returned counter.
///
/// An all-digit (or empty) stem is left alone with no counter so it renders
/// back unchanged, leading zeros included: taking `01` as counter 1 would name
/// `01.esp`'s Archive `1.bsa`, which that plugin does not load. Digits too
/// large for `u32` also stay in the name.
fn eat_digits(name: &mut String) -> Option<u32> {
    let digits = name.bytes().rev().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits == name.len() {
        return None;
    }
    let start = name.len() - digits;
    let counter = name[start..].parse().ok()?;
    name.truncate(start);
    Some(counter)
}

/// Removes and returns the text after the last ` - ` in `name` when it is
/// exactly the game's suffix or texture suffix; otherwise leaves `name` alone
/// and returns an empty suffix.
fn eat_suffix(name: &mut String, rules: &ArchiveRules) -> String {
    let Some(position) = name.rfind(SUFFIX_SEPARATOR) else {
        return String::new();
    };
    let suffix = &name[position + SUFFIX_SEPARATOR.len()..];
    if Some(suffix) != rules.suffix && Some(suffix) != rules.texture_suffix {
        return String::new();
    }
    let suffix = suffix.to_owned();
    name.truncate(position);
    suffix
}

/// Splits a file name into its stem and its extension (with the dot): the
/// extension starts at the last dot, except that a leading dot (`.esp`) and
/// the names `.` and `..` have none. Unlike [`std::path::Path::extension`], a
/// trailing dot is an extension (`foo.` gives `.`).
pub(crate) fn split_file_name(name: &str) -> (&str, &str) {
    if name == "." || name == ".." {
        return (name, "");
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}
