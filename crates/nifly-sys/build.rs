//! Builds vendored nifly and CAO's C shim over it with `cc` (#460).
//!
//! nifly's own build is one static library of 13 sources with no configure
//! step, so `cc` reproduces it from an explicit file list. The flags mirror
//! nifly's CMake options; see `vendor/nifly/VENDORED.md` for the pin and patch.

use std::path::Path;

/// nifly's sources, as its own `src/CMakeLists.txt` lists them.
const NIFLY_SOURCES: [&str; 13] = [
    "Animation",
    "BasicTypes",
    "bhk",
    "ExtraData",
    "Factory",
    "Geometry",
    "NifFile",
    "Nodes",
    "Objects",
    "Particles",
    "Shaders",
    "Skin",
    "Object3d",
];

fn main() {
    build_nifly();
}

/// Compiles nifly and `shim/cao_nif.cpp` into one static library.
fn build_nifly() {
    const SHIM: &str = "shim/cao_nif.cpp";
    let nifly = Path::new("vendor/nifly");

    // A directory makes Cargo rerun when any file under it changes.
    println!("cargo:rerun-if-changed={SHIM}");
    println!("cargo:rerun-if-changed={}", nifly.display());

    cc::Build::new()
        .cpp(true)
        // nifly's declared standard (its CMakeLists.txt); the patch makes C++20
        // compile too, but C++17 is what nifly is tested with.
        .std("c++17")
        .include(nifly.join("include"))
        .include(nifly.join("external"))
        .files(
            NIFLY_SOURCES
                .iter()
                .map(|name| nifly.join("src").join(format!("{name}.cpp"))),
        )
        .file(SHIM)
        // `cc` passes no exception model. Without /EHsc MSVC does not unwind, so
        // the shim's catch-all would leak destructors (C4530). /EHsc also lets
        // the compiler assume `extern "C"` functions never throw, which holds
        // because every shim entry point catches everything. /bigobj and
        // /Zc:inline are nifly's own MSVC options.
        .flag("/EHsc")
        .flag("/bigobj")
        .flag("/Zc:inline")
        // nifly is third-party code we never edit; its warnings are noise here.
        .warnings(false)
        .compile("nifly_cao");
}
