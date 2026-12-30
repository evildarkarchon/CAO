//! nifly mesh operations for Cathedral Assets Optimizer.
//!
//! [`Nif`] is one loaded Mesh. It wraps a hand-written plain C ABI shim
//! (`shim/cao_nif.cpp`) over nifly vendored at `5504832`, built by `build.rs`
//! with `cc`. Every `unsafe` call the mesh backend needs lives in this crate, so
//! the rest of the workspace keeps `unsafe_code = "forbid"`.
//!
//! The design follows the #460 research (`docs/research/nifly-rust-bindings.md`
//! on the `research/nifly-rust-bindings` branch):
//!
//! - A C++ exception inside nifly becomes [`NifError::Exception`], never an
//!   abort, and leaves the handle empty; nifly's own load codes become
//!   [`NifError::Load`], and unexpected in-memory serialization failures become
//!   [`NifError::Serialize`].
//! - A Mesh is read into memory here and handed to nifly as bytes, so a file
//!   that cannot be read ([`NifError::Read`]) is told apart from one nifly
//!   cannot parse, which nifly's own load code 1 conflates.
//! - [`Nif::save_bytes`] serializes purely in memory through a seekable C++
//!   buffer and releases that scratch buffer once copied into Rust, so callers
//!   write the bytes through their own file-safety boundary.
//! - An empty handle refuses every call that reads or changes the Mesh with
//!   [`NifError::NotLoaded`]: nifly would index through a null pointer.
//! - Texture paths are bytes ([`TexturePaths`]), because NIF strings carry no
//!   encoding.
//! - [`Nif::optimize_for`] builds nifly's `NiVersion` with `SetFile`,
//!   `SetStream` and `SetUser` in that order so the header version string
//!   rebuilds cleanly.
//!
//! A nifly call cannot be interrupted, and a corrupt file can keep `load`
//! busy for minutes, so cancellation waits for the call in progress.

mod ffi;

use std::ffi::c_char;
use std::path::Path;
use std::ptr::NonNull;

/// Why a nifly operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NifError {
    /// The Mesh file could not be read, such as when it is missing, access is
    /// denied, or another process holds it open without sharing it. The
    /// message is the I/O error's. Nothing about the file's content is known.
    #[error("the file could not be read: {0}")]
    Read(String),
    /// `NifFile::Load` returned a non-zero code for bytes that were read: 1
    /// when the header is invalid (an empty file included), 2 for an
    /// unsupported version, 3 for an unknown block type in a file without
    /// block sizes (before 20.2.0.5).
    #[error("{}", describe_load_code(*code))]
    Load { code: i32 },
    /// `NifFile::Save` failed to serialize the Mesh into memory.
    #[error("nifly failed to serialize the Mesh")]
    Serialize,
    /// nifly, or the standard library under it, threw a C++ exception, such as
    /// `std::bad_alloc` from a count read out of a corrupt file. The message is
    /// the exception's `what()`, decoded lossily. The handle is left empty, as
    /// after a failed load, since the exception may have stopped nifly half
    /// way through building or changing the Mesh.
    #[error("nifly raised a C++ exception: {0}")]
    Exception(String),
    /// The handle holds no Mesh: it was never loaded, or a failed load or an
    /// exception emptied it.
    #[error("no Mesh is loaded")]
    NotLoaded,
}

/// The [`NifError::Load`] message for nifly load `code`.
fn describe_load_code(code: i32) -> String {
    match code {
        1 => "nifly cannot read this file's header (load code 1)".to_owned(),
        2 => "nifly cannot load this file version (load code 2)".to_owned(),
        3 => "nifly cannot skip an unknown block in a file without block sizes (load code 3)"
            .to_owned(),
        other => format!("nifly failed to load the file (load code {other})"),
    }
}

/// A NIF version triple, as nifly's `NiVersion` holds it and CAO profiles
/// store it (`meshesFileVersion`, `meshesUser`, `meshesStream`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NifVersion {
    /// The `NiFileVersion` value, e.g. `0x14020007` for 20.2.0.7.
    pub file: u32,
    /// The user version.
    pub user: u32,
    /// The Bethesda stream version: 83 for Skyrim LE, 100 for SSE, 130 to 139
    /// for Fallout 4.
    pub stream: u32,
}

impl NifVersion {
    const V20_2_0_7: u32 = 0x1402_0007;

    /// Skyrim LE: nifly's `NiVersion::getSK()`.
    pub const SK: Self = Self {
        file: Self::V20_2_0_7,
        user: 12,
        stream: 83,
    };

    /// Skyrim Special Edition: nifly's `NiVersion::getSSE()`.
    pub const SSE: Self = Self {
        file: Self::V20_2_0_7,
        user: 12,
        stream: 100,
    };

    /// Fallout 4: nifly's `NiVersion::getFO4()`.
    pub const FO4: Self = Self {
        file: Self::V20_2_0_7,
        user: 12,
        stream: 130,
    };

    /// nifly's `NiVersion::IsSK()` (`BasicTypes.hpp`): file 20.2.0.7 and
    /// stream 83, whatever the user version.
    pub const fn is_sk(&self) -> bool {
        self.file == Self::V20_2_0_7 && self.stream == 83
    }

    /// nifly's `NiVersion::IsSSE()` (`BasicTypes.hpp`): file 20.2.0.7 and
    /// stream 100, whatever the user version.
    pub const fn is_sse(&self) -> bool {
        self.file == Self::V20_2_0_7 && self.stream == 100
    }

    /// Whether `OptimizeFor` converts a Mesh of this version towards
    /// `target`: only Skyrim LE to SSE and SSE to LE do, as nifly's
    /// `NifFile::OptimizeFor` decides. Any other pair is the no-op that sets
    /// [`OptimizeReport::version_mismatch`].
    pub const fn converts_to(&self, target: &Self) -> bool {
        (self.is_sk() && target.is_sse()) || (self.is_sse() && target.is_sk())
    }
}

/// nifly's `NifLoadOptions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoadOptions {
    /// Load as a terrain file, which changes texture-path cleanup and makes
    /// `OptimizeFor` keep duplicate shape names.
    pub is_terrain: bool,
}

/// nifly's `OptOptions`. `calcBounds` keeps nifly's default, `true`, as CAO
/// never changes it.
///
/// There is no `Default`: nifly defaults `removeParallax` to `true` while CAO
/// always passes `false`, so callers state it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptimizeOptions {
    /// The version to convert to. Only Skyrim LE to SSE and SSE to LE convert;
    /// any other pair is a no-op that sets
    /// [`OptimizeReport::version_mismatch`].
    pub target: NifVersion,
    /// Use the formats head parts need. Only for Headpart Meshes.
    pub head_parts: bool,
    /// Remove parallax shader flags and texture paths.
    pub remove_parallax: bool,
}

/// nifly's `OptResult`: what one `OptimizeFor` call did.
///
/// Shape names are NIF strings in no particular encoding; they are decoded
/// lossily, for logging.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OptimizeReport {
    /// The versions were not an LE/SSE pair, so nothing changed.
    pub version_mismatch: bool,
    /// Duplicate shape names were renamed.
    pub dupes_renamed: bool,
    /// Shapes whose vertex colours were removed.
    pub shapes_vcolors_removed: Vec<String>,
    /// Shapes whose normals were removed.
    pub shapes_normals_removed: Vec<String>,
    /// Shapes whose skin partitions were triangulated.
    pub shapes_part_triangulated: Vec<String>,
    /// Shapes that received missing tangents and bitangents.
    pub shapes_tangents_added: Vec<String>,
    /// Shapes whose parallax settings were removed.
    pub shapes_parallax_removed: Vec<String>,
}

/// One nifly `NifFile`: a Mesh loaded from disk, or nothing yet.
///
/// A `Nif` is `Send` but not `Sync`. Every call, even enumerating texture
/// paths, mutates shim state, and `NifFile` has no internal locking:
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<nifly_sys::Nif>();
/// ```
pub struct Nif {
    raw: NonNull<ffi::CaoNif>,
}

// SAFETY: a handle owns its `NifFile` and shim state outright, and nifly has no
// thread affinity. Its one mutable global, the block factory registry, is a
// function-local static (thread-safe initialisation under MSVC) that is only
// read afterwards (#460), so handles on different threads share nothing mutable.
unsafe impl Send for Nif {}

impl Nif {
    /// An empty handle; [`is_valid`](Self::is_valid) is `false` until a load
    /// succeeds.
    ///
    /// # Panics
    ///
    /// If the shim cannot allocate the handle.
    pub fn new() -> Self {
        // SAFETY: no preconditions; null means allocation failed.
        let raw = unsafe { ffi::cao_nif_new() };
        Self {
            raw: NonNull::new(raw).expect("out of memory allocating a nifly handle"),
        }
    }

    /// Loads the Mesh at `path`, replacing whatever this handle held.
    ///
    /// The file is read whole into memory here and nifly parses the bytes, so
    /// a file that cannot be read is [`NifError::Read`] with the I/O error,
    /// never a nifly load code. On any failure the handle is left empty, so
    /// [`is_valid`](Self::is_valid) is `false`.
    ///
    /// # Errors
    ///
    /// [`NifError::Read`] when the file cannot be read, [`NifError::Load`]
    /// when nifly refuses its bytes, and [`NifError::Exception`] when nifly
    /// throws while parsing them.
    pub fn load(&mut self, path: &Path, options: LoadOptions) -> Result<(), NifError> {
        match std::fs::read(path) {
            Ok(bytes) => self.load_bytes(&bytes, options),
            Err(error) => {
                // SAFETY: `self.raw` is live and exclusively borrowed.
                unsafe { ffi::cao_nif_clear(self.raw.as_ptr()) };
                Err(NifError::Read(error.to_string()))
            }
        }
    }

    /// Loads a Mesh from the bytes of a NIF file, replacing whatever this
    /// handle held. On failure the handle is left empty.
    ///
    /// # Errors
    ///
    /// [`NifError::Load`] when nifly refuses the bytes, and
    /// [`NifError::Exception`] when it throws while parsing them.
    pub fn load_bytes(&mut self, bytes: &[u8], options: LoadOptions) -> Result<(), NifError> {
        // SAFETY: `self.raw` is live and exclusively borrowed; `bytes` outlives
        // the call, and the shim only reads them during it.
        let status = unsafe {
            ffi::cao_nif_load_from_memory(
                self.raw.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                options.is_terrain,
            )
        };
        match self.status(status)? {
            ffi::OK => Ok(()),
            code => Err(NifError::Load { code }),
        }
    }

    /// Serializes the Mesh into NIF bytes in memory.
    ///
    /// Like nifly's `Save`, this first updates bounds, deletes unreferenced
    /// blocks and sorts blocks, so it changes the in-memory Mesh too. The
    /// shim's temporary C++ serialization buffer is released as soon as the
    /// bytes are copied into the returned `Vec<u8>`.
    ///
    /// # Errors
    ///
    /// [`NifError::Serialize`] when nifly fails to serialize the Mesh into the
    /// in-memory stream, [`NifError::NotLoaded`] for an empty handle, and
    /// [`NifError::Exception`] when nifly throws (for example `std::bad_alloc`).
    pub fn save_bytes(&mut self) -> Result<Vec<u8>, NifError> {
        struct ReleaseSavedBytes(NonNull<ffi::CaoNif>);
        impl Drop for ReleaseSavedBytes {
            fn drop(&mut self) {
                // SAFETY: `self.0` stays live for the duration of `save_bytes`.
                unsafe { ffi::cao_nif_release_saved_bytes(self.0.as_ptr()) };
            }
        }

        let (mut ptr, mut len) = (std::ptr::null(), 0);
        // SAFETY: `self.raw` is live and exclusively borrowed; `ptr` and `len`
        // are valid out-pointers for the shim to write.
        let status = unsafe { ffi::cao_nif_save_to_memory(self.raw.as_ptr(), &mut ptr, &mut len) };
        let release = ReleaseSavedBytes(self.raw);
        let result = match self.status(status)? {
            ffi::OK => {
                // SAFETY: on `OK`, `ptr` points to `len` initialized bytes
                // owned by the handle until `release` drops below.
                Ok(unsafe { borrowed_bytes(ptr.cast::<c_char>(), len) }.to_vec())
            }
            _ => Err(NifError::Serialize),
        };
        drop(release);
        result
    }

    /// Whether a Mesh is loaded: nifly's `IsValid`.
    pub fn is_valid(&self) -> bool {
        // SAFETY: `self.raw` is live; the call only reads a flag.
        unsafe { ffi::cao_nif_is_valid(self.raw.as_ptr()) }
    }

    /// nifly's `IsSSECompatible`: no shape uses triangle strips, in its
    /// geometry or its skin partitions.
    pub fn is_sse_compatible(&mut self) -> Result<bool, NifError> {
        let mut compatible = false;
        // SAFETY: `self.raw` is live and exclusively borrowed; `compatible` is
        // a valid place for the shim to write.
        let status = unsafe { ffi::cao_nif_is_sse_compatible(self.raw.as_ptr(), &mut compatible) };
        self.status(status)?;
        Ok(compatible)
    }

    /// The loaded Mesh's header version.
    ///
    /// # Errors
    ///
    /// [`NifError::NotLoaded`] for an empty handle.
    pub fn version(&self) -> Result<NifVersion, NifError> {
        let mut version = NifVersion {
            file: 0,
            user: 0,
            stream: 0,
        };
        // SAFETY: `self.raw` is live; the three fields are valid places for
        // the shim to write, and it only reads the handle.
        let status = unsafe {
            ffi::cao_nif_version(
                self.raw.as_ptr(),
                &mut version.file,
                &mut version.user,
                &mut version.stream,
            )
        };
        self.status(status)?;
        Ok(version)
    }

    /// Runs nifly's `OptimizeFor` and reports what it did.
    pub fn optimize_for(&mut self, options: &OptimizeOptions) -> Result<OptimizeReport, NifError> {
        let target = options.target;
        // SAFETY: `self.raw` is live and exclusively borrowed.
        let status = unsafe {
            ffi::cao_nif_optimize_for(
                self.raw.as_ptr(),
                target.file,
                target.user,
                target.stream,
                options.head_parts,
                options.remove_parallax,
            )
        };
        self.status(status)?;

        // SAFETY: `self.raw` is live; the call only reads the stored result.
        let flags = unsafe { ffi::cao_nif_opt_flags(self.raw.as_ptr()) };
        Ok(OptimizeReport {
            version_mismatch: flags & ffi::OPT_VERSION_MISMATCH != 0,
            dupes_renamed: flags & ffi::OPT_DUPES_RENAMED != 0,
            shapes_vcolors_removed: self.optimization_names(ffi::OPT_VCOLORS_REMOVED),
            shapes_normals_removed: self.optimization_names(ffi::OPT_NORMALS_REMOVED),
            shapes_part_triangulated: self.optimization_names(ffi::OPT_PART_TRIANGULATED),
            shapes_tangents_added: self.optimization_names(ffi::OPT_TANGENTS_ADDED),
            shapes_parallax_removed: self.optimization_names(ffi::OPT_PARALLAX_REMOVED),
        })
    }

    /// The texture paths every shape references, in nifly's order, for
    /// reading and rewriting in place.
    ///
    /// The view is taken now; a shape sharing a texture set with another
    /// lists its paths again, and both entries refer to the same string.
    pub fn texture_paths(&mut self) -> Result<TexturePaths<'_>, NifError> {
        let mut len = 0;
        // SAFETY: `self.raw` is live and exclusively borrowed; `len` is a valid
        // place for the shim to write.
        let status = unsafe { ffi::cao_nif_texture_count(self.raw.as_ptr(), &mut len) };
        self.status(status)?;
        Ok(TexturePaths { nif: self, len })
    }

    /// Splits a shim status into a non-negative code, or the exception error.
    ///
    /// # Panics
    ///
    /// On [`ffi::BAD_ARGUMENT`]: this wrapper validates every index and keeps
    /// the texture snapshot fresh, so the shim rejecting one is a bug here.
    fn status(&self, status: i32) -> Result<i32, NifError> {
        match status {
            ffi::EXCEPTION => Err(NifError::Exception(self.last_error())),
            ffi::NOT_LOADED => Err(NifError::NotLoaded),
            ffi::BAD_ARGUMENT => panic!("the nifly shim rejected an argument nifly-sys validated"),
            code => Ok(code),
        }
    }

    /// The message of the exception the last call caught, copied out.
    fn last_error(&self) -> String {
        let mut ptr = std::ptr::null();
        // SAFETY: `self.raw` is live; the shim points `ptr` at its message.
        let len = unsafe { ffi::cao_nif_last_error(self.raw.as_ptr(), &mut ptr) };
        // SAFETY: the message is `len` bytes and stays put until the next call,
        // and it is copied before this borrow of `self` ends.
        String::from_utf8_lossy(unsafe { borrowed_bytes(ptr, len) }).into_owned()
    }

    /// One of the last `OptimizeFor` result's shape-name lists (an
    /// `ffi::OPT_*` field), decoded lossily.
    fn optimization_names(&self, field: i32) -> Vec<String> {
        // SAFETY: `self.raw` is live; the calls only read the stored result.
        let count = unsafe { ffi::cao_nif_opt_name_count(self.raw.as_ptr(), field) };
        (0..count)
            .map(|index| {
                let (mut ptr, mut len) = (std::ptr::null(), 0);
                // SAFETY: as above, with `index` below the count just read; the
                // name is copied before this borrow of `self` ends.
                unsafe {
                    let found =
                        ffi::cao_nif_opt_name(self.raw.as_ptr(), field, index, &mut ptr, &mut len);
                    debug_assert!(found, "shape name {index} of {count} missing");
                    String::from_utf8_lossy(borrowed_bytes(ptr, len)).into_owned()
                }
            })
            .collect()
    }
}

impl Default for Nif {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Nif {
    fn drop(&mut self) {
        // SAFETY: `self.raw` came from `cao_nif_new` and is freed only here.
        unsafe { ffi::cao_nif_free(self.raw.as_ptr()) }
    }
}

/// A Mesh's texture paths, borrowed from [`Nif::texture_paths`].
///
/// It holds the `Nif` mutably, so the Mesh cannot be reloaded, optimized or
/// saved, which would leave the paths dangling, while it lives.
pub struct TexturePaths<'a> {
    nif: &'a mut Nif,
    len: usize,
}

impl TexturePaths<'_> {
    /// How many texture references the shapes hold, repeats included.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no shape references a texture.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The path at `index`, as raw bytes, or `None` past the end or once a
    /// failed [`set`](Self::set) has emptied the Mesh.
    pub fn get(&self, index: usize) -> Option<&[u8]> {
        let (mut ptr, mut len) = (std::ptr::null(), 0);
        // SAFETY: `self.nif.raw` is live, and the snapshot is fresh because
        // `self` holds the `Nif` mutably since taking it.
        let found =
            unsafe { ffi::cao_nif_texture_get(self.nif.raw.as_ptr(), index, &mut ptr, &mut len) };
        // SAFETY: the bytes belong to a string inside the Mesh. Only `set`,
        // which needs `&mut self`, can change or move it, so it outlives this
        // shared borrow.
        found.then(|| unsafe { borrowed_bytes(ptr, len) })
    }

    /// Replaces the path at `index` with `path`. Every other index referring
    /// to the same string sees the new value.
    ///
    /// # Errors
    ///
    /// [`NifError::Exception`] when the copy throws, which empties the Mesh;
    /// every later call through this view is then [`NifError::NotLoaded`].
    ///
    /// # Panics
    ///
    /// If `index` is not below [`len`](Self::len).
    pub fn set(&mut self, index: usize, path: &[u8]) -> Result<(), NifError> {
        assert!(
            index < self.len,
            "texture index {index} out of range for {} texture paths",
            self.len
        );
        // SAFETY: `self.nif.raw` is live and exclusively borrowed; the snapshot
        // is fresh (see `get`) and `index` in range; `path` outlives the call,
        // which copies it.
        let status = unsafe {
            ffi::cao_nif_texture_set(
                self.nif.raw.as_ptr(),
                index,
                path.as_ptr().cast::<c_char>(),
                path.len(),
            )
        };
        self.nif.status(status).map(drop)
    }
}

/// Borrows `len` bytes at `ptr` from the shim.
///
/// # Safety
///
/// Unless `len` is 0, `ptr` must point to `len` initialised bytes that stay
/// valid and unchanged for `'a`.
unsafe fn borrowed_bytes<'a>(ptr: *const c_char, len: usize) -> &'a [u8] {
    if len == 0 {
        // `from_raw_parts` needs a non-null pointer even for an empty slice.
        return &[];
    }
    // SAFETY: guaranteed by the caller.
    unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(file_name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("vendor/nifly/tests")
            .join(file_name)
    }

    /// nifly never throws by itself, so this drives a real
    /// `std::ios_base::failure` up through nifly's `Load` frames: a truncated
    /// file read from a stream whose exception mask covers end-of-file.
    #[test]
    fn an_exception_inside_nifly_becomes_an_error() {
        let bytes = std::fs::read(fixture("TestNifFile_Static_SE.nif")).unwrap();
        let truncated = &bytes[..64];
        let mut nif = Nif::new();

        // SAFETY: `nif.raw` is live and exclusively borrowed; `truncated`
        // outlives the call.
        let status = unsafe {
            ffi::cao_nif_load_from_throwing_stream(
                nif.raw.as_ptr(),
                truncated.as_ptr(),
                truncated.len(),
            )
        };
        let error = nif.status(status).unwrap_err();

        let NifError::Exception(message) = &error else {
            panic!("expected an exception, got {error:?}");
        };
        assert!(!message.is_empty(), "the exception's what() is kept");
        assert!(!nif.is_valid());

        // The handle survives the exception and loads normally afterwards.
        nif.load(
            &fixture("TestNifFile_Static_SE.nif"),
            LoadOptions::default(),
        )
        .unwrap();
        assert!(nif.is_valid());
    }

    /// Audit FFI-2. `NifFile::Load` sets the block count from the header,
    /// fills the blocks, and only then points the header at them, so an
    /// exception inside the block loop used to leave a count over a null
    /// pointer that the next reader indexed through: an access violation, not
    /// a catchable error. The truncation here falls inside the blocks, past
    /// the header, unlike the test above. The handle must come back empty and
    /// every reader must say so.
    #[test]
    fn an_exception_among_the_blocks_leaves_an_empty_handle() {
        let bytes = std::fs::read(fixture("TestNifFile_Static_SE.nif")).unwrap();
        let mut header_end = 0;
        // SAFETY: `bytes` outlives the call; `header_end` is a valid place to write.
        let parsed =
            unsafe { ffi::cao_nif_header_length(bytes.as_ptr(), bytes.len(), &mut header_end) };
        assert_eq!(parsed, ffi::OK, "the fixture's header parses");
        assert!(header_end < bytes.len(), "the fixture has blocks");
        let truncated = &bytes[..header_end + (bytes.len() - header_end) / 2];
        let mut nif = Nif::new();

        // SAFETY: `nif.raw` is live and exclusively borrowed; `truncated`
        // outlives the call.
        let status = unsafe {
            ffi::cao_nif_load_from_throwing_stream(
                nif.raw.as_ptr(),
                truncated.as_ptr(),
                truncated.len(),
            )
        };

        assert!(
            matches!(nif.status(status), Err(NifError::Exception(_))),
            "a read past the end throws"
        );
        assert!(!nif.is_valid());
        assert_eq!(nif.is_sse_compatible(), Err(NifError::NotLoaded));
        assert_eq!(nif.version(), Err(NifError::NotLoaded));
        assert_eq!(nif.texture_paths().err(), Some(NifError::NotLoaded));
        assert_eq!(nif.save_bytes(), Err(NifError::NotLoaded));
        let options = OptimizeOptions {
            target: NifVersion::SSE,
            head_parts: false,
            remove_parallax: false,
        };
        assert_eq!(nif.optimize_for(&options).err(), Some(NifError::NotLoaded));

        nif.load_bytes(&bytes, LoadOptions::default()).unwrap();
        assert!(nif.is_valid());
    }
}
