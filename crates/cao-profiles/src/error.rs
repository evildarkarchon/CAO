//! Why a profile could not be loaded, saved or created.

use std::io;
use std::path::PathBuf;

use crate::ini::{IniError, Value};

/// Why a profile could not be loaded, saved or created.
#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    /// The profile has no `profile.ini`, so it is not a profile (C++: "Selected
    /// profile is unavailable").
    #[error("the profile has no `{}`", path.display())]
    Unavailable { path: PathBuf },
    /// An INI file exists but could not be read.
    #[error("cannot read `{}`: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// An INI file could not be written or replaced. The old file is unchanged.
    #[error("cannot write `{}`: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// `profile.ini` has a line QSettings rejects, which a save would drop.
    /// [`crate::Profile::load_settings`] reports this, so the GUI and Preparing
    /// both refuse the Profile rather than lose the line.
    #[error("`{}` cannot be read: line {line} {reason}", path.display())]
    Malformed {
        path: PathBuf,
        line: usize,
        reason: &'static str,
    },
    /// A key holds a value CAO does not accept, such as a `bsaGame`, Mesh Target
    /// axis, or Texture Target format outside its closed set (see
    /// [`crate::ClosedSet`]), so the Profile is unreadable.
    ///
    /// `file` is the file's name (`profile.ini`) and `key` its `Section/key`.
    /// `value` is the text as written, `None` when the key is missing.
    /// `accepted` describes what the key accepts, phrased to follow
    /// "expected", such as `one of 11, 12`.
    #[error(
        "`{file}`: `{key}` is {}; expected {accepted}",
        shown_value(value.as_deref())
    )]
    UnsupportedValue {
        file: String,
        key: String,
        value: Option<String>,
        accepted: String,
    },
    /// An auxiliary list (`ignoredMods.txt`, `FilesToNotPack.txt` or
    /// `customHeadparts.txt`) exists but could not be read. Reading it as empty
    /// would process excluded mods, pack excluded files or miss Headpart Meshes,
    /// so the run refuses it instead.
    #[error("the list `{}` exists but could not be read: {source}", path.display())]
    AuxiliaryList {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// `name` cannot name a new profile: it is taken, empty, or not a name
    /// Windows can give a directory of its own. `reason` says which, in words
    /// the "New profile" dialog shows as they are.
    #[error("`{name}` cannot be a profile name: {reason}")]
    InvalidName { name: String, reason: &'static str },
    /// A new profile's files could not be copied from its base.
    #[error("cannot create the profile at `{}`: {source}", path.display())]
    Create {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl From<IniError> for ProfileError {
    fn from(error: IniError) -> Self {
        match error {
            IniError::Read { path, source } => Self::Read { path, source },
            IniError::Write { path, source } => Self::Write { path, source },
        }
    }
}

impl ProfileError {
    /// A [`ProfileError::UnsupportedValue`] for `key` (`Section/key`) of
    /// `profile.ini`, the only file whose values are checked.
    ///
    /// `value` is what was rejected: the key's whole value, or one entry of a
    /// list. It is quoted as the file writes it, and a missing key
    /// ([`Value::Invalid`]) shows as missing. `accepted` follows "expected".
    pub(crate) fn unsupported_value(key: &str, value: &Value, accepted: impl Into<String>) -> Self {
        Self::UnsupportedValue {
            file: "profile.ini".to_owned(),
            key: key.to_owned(),
            value: match value {
                Value::Invalid => None,
                value => Some(value.to_written()),
            },
            accepted: accepted.into(),
        }
    }
}

/// A rejected value as [`ProfileError::UnsupportedValue`] shows it: quoted as
/// written, or `missing` when the key is absent.
fn shown_value(value: Option<&str>) -> String {
    value.map_or_else(|| "missing".to_owned(), |value| format!("`{value}`"))
}
