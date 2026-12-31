//! QSettings-compatible INI reader and writer.
//!
//! CAO keeps settings in QSettings-format INI files: `profiles/common.ini` and each
//! profile's `settings.ini` and `profile.ini`. This module reads existing users'
//! QSettings INI files unchanged (including legacy `@Variant(…)` and `@Invalid()`
//! values, quoting, escapes, line continuations, and multi-line quoted values) and
//! preserves unknown keys across atomic saves.
//!
//! Keys are full paths (`"Textures/texturesFormat"`, or `"profile"` for a root key
//! under `[General]`). Lookup ignores case; writing keeps each key's original
//! spelling and place.
//!
//! For hand-edited files, the reader also accepts:
//! - a plain scalar where a list is expected, read as a one-element list
//!   ([`Value::list_entries`]);
//! - a line starting with `#` as a comment;
//! - UTF-8 with a leading BOM (BOM skipped) or without a BOM when the whole file is
//!   valid UTF-8, falling back to Latin-1 otherwise.

mod read;
#[cfg(test)]
mod read_tests;
mod value;
mod write;
#[cfg(test)]
mod write_tests;

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) use value::Value;

/// The settings of one INI file, in file order.
///
/// Holds every key with its value, including keys CAO does not know, so a save
/// preserves them.
#[derive(Debug, Clone, Default)]
pub(crate) struct IniFile {
    entries: Vec<Entry>,
    /// Lowercased key → index into `entries`.
    index: HashMap<String, usize>,
    format_error: Option<FormatError>,
}

/// One key in file order, with the spelling it was first read or set with.
#[derive(Debug, Clone)]
struct Entry {
    key: String,
    value: Value,
}

/// A malformed line encountered while parsing an INI file.
///
/// The rest of the file is still read. A `profile.ini` with a format error is
/// refused as unreadable, in the GUI and in Preparing alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FormatError {
    /// The 1-based physical line the error starts on.
    pub(crate) line: usize,
    pub(crate) kind: FormatErrorKind,
}

/// The two syntax errors rejected while parsing an INI file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormatErrorKind {
    /// A `[` section header with no `]` on its line.
    UnclosedSection,
    /// A line with no `=` that is not a `;` or `#` comment.
    MissingEquals,
}

impl FormatErrorKind {
    /// How this format error is described after `line {line} `.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::UnclosedSection => "opens a section with `[` but never closes it with `]`",
            Self::MissingEquals => "has no `=` and is not a comment",
        }
    }
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {} {}", self.line, self.kind.reason())
    }
}

/// Why an INI file could not be loaded or saved.
#[derive(Debug, thiserror::Error)]
pub(crate) enum IniError {
    /// The file exists but could not be read.
    #[error("cannot read `{}`: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The file could not be written or replaced. The old file is unchanged.
    #[error("cannot write `{}`: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl IniFile {
    /// Empty settings, as for a file that does not exist.
    fn new() -> Self {
        Self::default()
    }

    /// Parses QSettings-compatible INI bytes. Never fails: a malformed line is
    /// recorded in [`IniFile::format_error`] and the rest of the file is still read.
    fn parse(bytes: &[u8]) -> Self {
        read::parse(bytes)
    }

    /// Reads the INI file at `path`. A missing file gives empty settings.
    ///
    /// # Errors
    /// [`IniError::Read`] when the file exists but cannot be read.
    pub(crate) fn load(path: &Path) -> Result<Self, IniError> {
        match fs::read(path) {
            Ok(bytes) => Ok(Self::parse(&bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::new()),
            Err(source) => Err(IniError::Read {
                path: path.to_owned(),
                source,
            }),
        }
    }

    /// The first malformed line encountered during parsing, if any.
    pub(crate) fn format_error(&self) -> Option<&FormatError> {
        self.format_error.as_ref()
    }

    /// The value of `key`, ignoring case, or `None` when it is missing.
    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.index
            .get(&key.to_lowercase())
            .map(|&i| &self.entries[i].value)
    }

    /// The value of `key`, ignoring case, or [`Value::Invalid`] when it is missing,
    /// which converts to `false`, `0`, `""` and `[]`.
    pub(crate) fn value(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&value::INVALID)
    }

    /// Sets `key` to `value`. An existing key, matched ignoring case, keeps its
    /// spelling and place and takes the new value; a new key is appended to its
    /// section, and a new section to the file.
    pub(crate) fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.insert(key.to_owned(), value.into());
    }

    /// Removes `key`, matched ignoring case, so a save leaves it out. Every other
    /// key keeps its place. Nothing happens when `key` is missing.
    pub(crate) fn remove(&mut self, key: &str) {
        let Some(removed) = self.index.remove(&key.to_lowercase()) else {
            return;
        };
        self.entries.remove(removed);
        // The entries after the removed one each moved up one place.
        for i in self.index.values_mut() {
            if *i > removed {
                *i -= 1;
            }
        }
    }

    /// Stores `value` under `key`, matching an existing key ignoring case. A match
    /// keeps its first spelling and its place and takes the new value (so duplicate
    /// keys take the last value in the first key's place); a new key goes at the end.
    fn insert(&mut self, key: String, value: Value) {
        match self.index.get(&key.to_lowercase()) {
            Some(&i) => self.entries[i].value = value,
            None => {
                self.index.insert(key.to_lowercase(), self.entries.len());
                self.entries.push(Entry { key, value });
            }
        }
    }

    /// Serializes the file as ASCII with CRLF line endings and sections in order.
    /// Comments and original formatting are not kept.
    fn to_bytes(&self) -> Vec<u8> {
        write::serialize(self)
    }

    /// Rewrites the file at `path` atomically: the bytes go to a temporary file in
    /// the same directory, which is flushed to disk and then renamed over `path`.
    /// Missing parent directories are created. On failure `path` is untouched and
    /// the temporary file is removed.
    ///
    /// # Errors
    /// [`IniError::Write`] when the directory, the temporary file or the rename fails.
    pub(crate) fn save(&self, path: &Path) -> Result<(), IniError> {
        let error = |source| IniError::Write {
            path: path.to_owned(),
            source,
        };
        let directory = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        fs::create_dir_all(directory).map_err(error)?;

        let (temporary, mut file) = create_temporary(directory, path).map_err(error)?;
        let written = file
            .write_all(&self.to_bytes())
            .and_then(|()| file.sync_all());
        // Close the handle first: Windows renames and deletes only closed files here.
        drop(file);
        if let Err(source) = written.and_then(|()| fs::rename(&temporary, path)) {
            // Best effort: the original error is the one worth reporting.
            let _ = fs::remove_file(&temporary);
            return Err(error(source));
        }
        Ok(())
    }
}

/// Creates a new, uniquely named temporary file beside `path`.
fn create_temporary(directory: &Path, path: &Path) -> io::Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map_or_else(|| "settings".into(), |name| name.to_string_lossy());
    loop {
        let candidate = directory.join(format!(
            "{name}.{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // `create_new` never reuses a file another writer left behind.
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}
