//! Private helpers shared by `cao-optimizers`'s in-crate unit tests.
//!
//! Scratch directories live under `std::env::temp_dir()` (Cargo does not set
//! `CARGO_TARGET_TMPDIR` when compiling library unit tests) and are
//! canonicalized with [`cao_winfs::canonical`] so paths are immune to Windows
//! 8.3 short-name differences.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use cao_core::run::{OptimizationRunResult, OptimizationRunService};
use cao_profiles::{Options, Profiles};
use directxtex::{CP_FLAGS_NONE, DDS_FLAGS_NONE, DXGI_FORMAT, ScratchImage};

use crate::run_request::run_request;

/// Serializes unit tests that start runs through `OptimizationRunService`:
/// one run may be active per process, and libtest runs tests concurrently.
pub(crate) fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs `options` under `profile` on `service` and waits for the result.
pub(crate) fn start_and_wait(
    service: &OptimizationRunService,
    profile: &str,
    options: &Options,
) -> Arc<OptimizationRunResult> {
    let request = run_request(profile, options, None).unwrap();
    service.start(request, None).unwrap().wait()
}

/// A fresh, empty, canonicalized directory under the system temp directory for
/// one unit test.
pub(crate) fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("cao-optimizers-unit").join(name);
    // A missing directory is the expected case; anything else surfaces below.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    cao_winfs::canonical(&dir).unwrap()
}

/// An app directory holding a copy of the repository's shipped `profiles/`.
pub(crate) fn app_dir(name: &str) -> PathBuf {
    let app = scratch_dir(name);
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles");
    copy_tree(&shipped, &app.join("profiles"));
    app
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Replaces one `key=value` line of a profile's `profile.ini`.
pub(crate) fn edit_profile(app: &Path, profile: &str, key: &str, value: &str) {
    let path = app.join("profiles").join(profile).join("profile.ini");
    let text = std::fs::read_to_string(&path).unwrap();
    let prefix = format!("{key}=");
    assert!(text.lines().any(|line| line.starts_with(&prefix)), "{key}");
    let edited: Vec<String> = text
        .lines()
        .map(|line| {
            if line.starts_with(&prefix) {
                format!("{prefix}{value}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    std::fs::write(&path, edited.join("\r\n")).unwrap();
}

/// The options a profile's `settings.ini` holds, as the GUI loads them.
pub(crate) fn profile_options(app: &Path, profile: &str) -> Options {
    Profiles::new(app)
        .open(profile)
        .load_options(&Options::default())
        .unwrap()
}

/// Writes a `size`×`size` single-mip DDS in `format` with a gradient.
pub(crate) fn write_dds(path: &Path, format: DXGI_FORMAT, size: usize) {
    let mut scratch = ScratchImage::default();
    scratch
        .initialize_2d(format, size, size, 1, 1, CP_FLAGS_NONE)
        .unwrap();
    for (index, byte) in scratch.pixels_mut().iter_mut().enumerate() {
        *byte = (index * 7) as u8;
    }
    let blob = scratch.save_dds(DDS_FLAGS_NONE).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, blob.buffer()).unwrap();
}

/// Writes `bytes` at `root/relative`, creating parent directories.
pub(crate) fn write(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
}

/// Synthetic plugin builders in the layout Skyrim and Fallout 4 write:
/// 24-byte record and group headers, and 6-byte field headers.
pub(crate) mod plugin {
    use std::io::Write;

    /// The record flag marking compressed record data.
    pub(crate) const COMPRESSED: u32 = 0x0004_0000;

    /// A record: its 24-byte header (`signature`, data size, `flags`, form id,
    /// version control, version, unknown), then `data`.
    pub(crate) fn record(signature: &[u8; 4], flags: u32, data: &[u8]) -> Vec<u8> {
        let mut bytes = signature.to_vec();
        bytes.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        bytes.extend(flags.to_le_bytes());
        bytes.extend(0x0000_0801_u32.to_le_bytes());
        bytes.extend([0; 4]);
        bytes.extend(44_u16.to_le_bytes());
        bytes.extend([0; 2]);
        bytes.extend(data);
        bytes
    }

    /// A top-level group of `label` records: its 24-byte header, whose size
    /// counts the header itself, then `contents`.
    pub(crate) fn group(label: &[u8; 4], contents: &[u8]) -> Vec<u8> {
        let mut bytes = b"GRUP".to_vec();
        bytes.extend(u32::try_from(24 + contents.len()).unwrap().to_le_bytes());
        bytes.extend(label);
        bytes.extend([0; 12]);
        bytes.extend(contents);
        bytes
    }

    /// A field: its 6-byte header (`signature`, `u16` size), then `data`.
    pub(crate) fn field(signature: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = signature.to_vec();
        bytes.extend(u16::try_from(data.len()).unwrap().to_le_bytes());
        bytes.extend(data);
        bytes
    }

    /// A NUL-terminated MODL field naming `path`.
    pub(crate) fn modl(path: &str) -> Vec<u8> {
        let mut data = path.as_bytes().to_vec();
        data.push(0);
        field(b"MODL", &data)
    }

    /// An HDPT record with an editor id and one MODL field naming `path`.
    pub(crate) fn hdpt(path: &str) -> Vec<u8> {
        let mut data = field(b"EDID", b"HairMale01\0");
        data.extend(modl(path));
        data.extend(field(b"DATA", &[1]));
        record(b"HDPT", 0, &data)
    }

    /// A plugin: its `TES4` header record, then `groups`.
    pub(crate) fn plugin(groups: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = record(b"TES4", 0, &field(b"HEDR", &[0; 12]));
        for group in groups {
            bytes.extend(group);
        }
        bytes
    }

    /// `fields` as compressed record data: their size, then their zlib stream.
    pub(crate) fn compressed(fields: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(fields).unwrap();
        let mut data = u32::try_from(fields.len()).unwrap().to_le_bytes().to_vec();
        data.extend(encoder.finish().unwrap());
        data
    }
}
