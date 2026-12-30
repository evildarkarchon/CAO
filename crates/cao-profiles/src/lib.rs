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
//! Its workspace dependencies are pure-Rust `cao-archive-rules` and `cao-core`
//! (with no `ba2` or C++ dependencies, ADR-0004): `bsaGame` reads straight into
//! [`cao_archive_rules::Game`], [`ProfileSettings`] derives the Profile's
//! Archive Rules and Profile Capabilities, [`Profile::load_for_run`] assembles
//! one run's [`PreparedProfile`] from a single Preparing read,
//! [`OptimizationMode::admission`] and [`WorkGroup`] derive Admission Rules,
//! and [`Options::run_request`] builds a validated Run Request (returning
//! [`RunRequestError`] on invalid options). Every path resolves against the
//! app directory the caller passes to [`Profiles::new`], never against the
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
mod run_request;
mod settings;
mod texture;

pub use archive_size::ArchiveSize;
pub use closed::ClosedSet;
pub use common::CommonSettings;
pub use error::ProfileError;
pub use ini::{FormatError, FormatErrorKind, IniError, IniFile, Value};
pub use mesh::{MeshFileVersion, MeshStreamVersion, MeshUserVersion};
pub use options::{OptimizationMode, Options};
pub use profiles::{DEFAULT_PROFILE, PreparedProfile, Profile, Profiles};
pub use run_request::{RunRequestError, WorkGroup};
pub use settings::ProfileSettings;
pub use texture::{TextureFormat, UnwantedFormat};
