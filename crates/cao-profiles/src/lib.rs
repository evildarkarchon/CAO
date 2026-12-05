//! Profiles and settings for Cathedral Assets Optimizer.
//!
//! Existing `profiles/` INI files load unchanged:
//! - [`ini`] is the QSettings-compatible INI reader and writer (#481).
//! - [`Profiles`] finds the profiles under an app directory and creates new ones from
//!   a base; [`Profile`] loads and saves one profile's files (#482).
//! - The models represent the three INI layers: [`CommonSettings`] (`common.ini`,
//!   which selects the profile), [`Options`] (a profile's `settings.ini`) and
//!   [`ProfileSettings`] (its `profile.ini`). The auxiliary text files fall back to
//!   `profiles/SSE` per file.
//!
//! Its only workspace dependency is pure-Rust `cao-archive-rules`, for
//! [`cao_archive_rules::Game`], the one name a game has: `bsaGame` reads straight into
//! it without pulling in `ba2` or C++ dependencies. It holds no Archive-table logic
//! and no notion of a Run Request; the composition root turns these models into one,
//! and builds a Profile's Archive Rules from `cao-archive-rules`. Every path resolves
//! against the app directory the caller passes to [`Profiles::new`], never against the
//! working directory.

mod archive_size;
mod auxiliary;
mod closed;
mod common;
mod error;
pub mod ini;
mod mesh;
mod options;
mod profiles;
mod settings;
mod texture;

pub use archive_size::ArchiveSize;
pub use closed::ClosedSet;
pub use common::CommonSettings;
pub use error::ProfileError;
pub use ini::{FormatError, FormatErrorKind, IniError, IniFile, Value};
pub use mesh::{MeshFileVersion, MeshStreamVersion, MeshUserVersion};
pub use options::{OptimizationMode, Options};
pub use profiles::{DEFAULT_PROFILE, Profile, Profiles};
pub use settings::ProfileSettings;
pub use texture::{TextureFormat, UnwantedFormat};
