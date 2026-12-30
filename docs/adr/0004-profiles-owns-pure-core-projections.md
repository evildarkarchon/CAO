# Profiles Owns Pure Core Projections

Keeping `cao-profiles` as a leaf INI crate forced every pure-Rust projection from a Profile and its options into `cao-core` — Archive Rules, Profile Capabilities, single-read Preparing assembly of a Selected Profile, Admission Rules, and Run Request construction — to live in `cao-optimizers`, coupling `cao-gui` and pure-Rust tests to C++ dependencies (`directxtex`, `nifly-sys`, `ba2`). `cao-profiles` therefore depends on pure-Rust `cao-core` (alongside `cao-archive-rules`) and owns all pure Profile-to-Core projections directly as methods on `ProfileSettings`, `Profile`, `OptimizationMode`, and `Options`. `cao-optimizers` retains only the native Texture Target (`DXGI_FORMAT`) and Mesh Target (`NifVersion`) mapping behind a crate-private adapter module and the composition root (`run_service`), keeping `cao-profiles` free of native dependencies.

## Considered Options

- **Keep projections in `cao-optimizers` with `cao-profiles` as a leaf INI crate**: leaves `cao-profiles` shallow and forces `cao-gui`'s form and controller modules plus pure-Rust Run Request and Selected Profile tests to compile and link C++.
- **Add a separate pure-Rust bridge crate between `cao-profiles` and `cao-core`**: avoids C++ dependencies, but adds a shallow single-purpose crate and still prevents placing projections as inherent methods on `ProfileSettings`, `Profile`, `OptimizationMode`, and `Options`.
