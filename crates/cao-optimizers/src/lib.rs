//! Asset backends and the composition root for Cathedral Assets Optimizer.
//!
//! This crate wires `cao-core`'s Optimization Run Service to the production
//! Texture (`directxtex`), Mesh (`nifly-sys`), Animation (`bin/hkxcmd.exe`),
//! and Archive (`cao-archive`, `cao-winfs`) backends. Those backend modules
//! stay crate-private; external callers enter through the narrow surface below:
//!
//! - [`run_service`] builds the production Optimization Run Service for an
//!   install directory, backed by its `profiles/` directory and
//!   `bin/hkxcmd.exe`.
//! - [`profile_capabilities`] derives a Profile's capabilities and Archive
//!   extension from its `profile.ini` settings, matching what Preparing uses.
//! - [`run_request`] validates the options form into a Run Request, returning
//!   [`RunSetupError`] on invalid options; [`admission`] and [`WorkGroup`]
//!   expose the same Admission Rules and work-group mapping to the UI.
//! - [`application_log`] is the `log` facade's sink `cao-gui` installs: the
//!   Application Log's HTML file, and the rows the Log tab shows (#470).

pub mod application_log;

mod animations;
mod archives;
mod backend;
mod composition;
mod device;
mod headparts;
mod mesh_references;
mod meshes;
mod plugins;
mod profile;
mod run_request;
#[cfg(test)]
mod test_support;
mod textures;

pub use composition::run_service;
pub use profile::profile_capabilities;
pub use run_request::{RunSetupError, WorkGroup, admission, run_request};
