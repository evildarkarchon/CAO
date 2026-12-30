//! Asset backends and the composition root for Cathedral Assets Optimizer.
//!
//! This crate wires `cao-core`'s Optimization Run Service to the production
//! Texture (`directxtex`), Mesh (`nifly-sys`), Animation (`bin/hkxcmd.exe`),
//! and Archive (`cao-archive`, `cao-winfs`) backends. Those backend modules
//! stay crate-private; external callers enter through [`run_service`], which
//! builds the production Optimization Run Service for an install directory,
//! backed by its `profiles/` directory and `bin/hkxcmd.exe`.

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
#[cfg(test)]
mod test_support;
mod textures;

pub use composition::run_service;
