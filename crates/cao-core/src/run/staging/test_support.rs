//! Shared filesystem helpers for `run::staging`'s in-crate unit tests.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use cao_winfs::canonical;

/// A fresh canonical Mod Root `<base>/mod` under the system temporary
/// directory, removed together with its parent wrapper `<base>` when dropped
/// so sidecar files (`mod.report`, `mod.child-output`, `mod-outside`,
/// `mod-shifted`) never accumulate. `CARGO_TARGET_TMPDIR` is set only for
/// integration tests.
pub(super) struct ScratchRoot {
    base: PathBuf,
    root: PathBuf,
}

impl ScratchRoot {
    pub(super) fn new(name: &str) -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir()
            .join("cao-core-unit")
            .join(format!("{name}-{}-{sequence}", std::process::id()));
        // A missing directory is the expected case; anything else surfaces in create_dir_all.
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("mod");
        std::fs::create_dir_all(&root).unwrap();
        let base = canonical(&base).unwrap();
        let root = canonical(&root).unwrap();
        Self { base, root }
    }

    pub(super) fn path(&self) -> &Path {
        &self.root
    }
}

impl Deref for ScratchRoot {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.root
    }
}

impl AsRef<Path> for ScratchRoot {
    fn as_ref(&self) -> &Path {
        &self.root
    }
}

impl Drop for ScratchRoot {
    fn drop(&mut self) {
        // Best effort: pins held by test registries drop first when the
        // ScratchRoot is declared before them.
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// Every file under `root` with its bytes, for proving a tree was not touched.
pub(super) fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    files
}

/// Creates the directory junction `link` pointing at `target`.
pub(super) fn junction(link: &Path, target: &Path) {
    let created = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("cmd runs");
    assert!(
        created.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
}

/// How many directory handles `pin_directory` has opened on this thread.
pub(super) fn directory_pins() -> usize {
    super::DIRECTORY_PINS.with(std::cell::Cell::get)
}

/// Whether renaming `directory` is refused, restoring it if it was not.
pub(super) fn renaming_denied(directory: &Path) -> bool {
    let shifted = directory.with_file_name(format!(
        "{}-shifted",
        directory.file_name().unwrap().to_string_lossy()
    ));
    match std::fs::rename(directory, &shifted) {
        Ok(()) => {
            std::fs::rename(&shifted, directory).unwrap();
            false
        }
        Err(_) => true,
    }
}
