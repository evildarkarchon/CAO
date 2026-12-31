//! Unit tests for single-pass Mod Root inventory scanning.

use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use cao_archive_rules::{ArchiveName, ArchiveRules, Game, NameKind};

use super::{ModRootScanStop, scan_mod_root};

/// A fresh, empty, canonical directory for one scenario under the system
/// temporary directory: `CARGO_TARGET_TMPDIR` exists only for integration
/// tests.
fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("cao-core-unit")
        .join(format!("{name}-{}", std::process::id()));
    // A missing directory is the expected case; anything else surfaces in create_dir_all.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    cao_winfs::canonical(&dir).unwrap()
}

/// Removes tracked paths on drop so unpaired-surrogate entries and junction
/// loops never outlive a test.
#[derive(Default)]
struct PathCleanup(Vec<PathBuf>);

impl PathCleanup {
    fn track(&mut self, path: PathBuf) -> PathBuf {
        self.0.push(path.clone());
        path
    }
}

impl Drop for PathCleanup {
    fn drop(&mut self) {
        for path in self.0.iter().rev() {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// A fresh, empty, canonical case-sensitive directory under the system temp
/// directory, or `None` when the host does not support per-directory case
/// sensitivity.
fn case_sensitive_scratch_dir(name: &str) -> Option<PathBuf> {
    let root = scratch_dir(name);
    let _ = std::process::Command::new("fsutil.exe")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&root)
        .arg("enable")
        .output();
    let probe = |file: &str| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(root.join(file))
            .is_ok()
    };
    let enabled = probe("case-probe") && probe("CASE-PROBE");
    for file in ["case-probe", "CASE-PROBE"] {
        let _ = std::fs::remove_file(root.join(file));
    }
    if !enabled {
        eprintln!("skipped: case-sensitive directories are unavailable on this host");
        return None;
    }
    Some(root)
}

fn junction(link: &Path, target: &Path) {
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

fn full_paths(items: &[ArchiveName]) -> Vec<PathBuf> {
    items.iter().map(ArchiveName::full_path).collect()
}

#[test]
fn scan_collects_ordinary_plugins_and_archives_and_skips_directories() {
    let root = scratch_dir("scan-ordinary-files");
    for name in [
        "Mod.esp",
        "Mod.esm",
        "Other.ESP",
        "Mod - Textures.bsa",
        "Pack.BSA",
        "Mod.ba2",
        "readme.txt",
    ] {
        std::fs::write(root.join(name), b"bytes").unwrap();
    }
    std::fs::create_dir(root.join("Folder.esp")).unwrap();
    std::fs::create_dir(root.join("Folder.bsa")).unwrap();
    // Nested plugins/Archives are ignored; the scan is top-level only.
    std::fs::write(root.join("Folder.esp").join("Nested.esp"), b"bytes").unwrap();

    let rules = ArchiveRules::get(Game::Sse);
    let mut inventory = scan_mod_root(&root, &rules, &|| false).expect("scan succeeds");
    inventory.plugins.sort();
    inventory.archives.sort();

    assert!(
        inventory
            .plugins
            .iter()
            .all(|item| item.kind == NameKind::Plugin && item.dir == root)
    );
    assert!(
        inventory
            .archives
            .iter()
            .all(|item| item.kind == NameKind::Archive && item.dir == root)
    );
    assert_eq!(
        full_paths(&inventory.plugins),
        [
            root.join("Mod.esm"),
            root.join("Mod.esp"),
            root.join("Other.ESP"),
        ]
    );
    assert_eq!(
        full_paths(&inventory.archives),
        [root.join("Mod - Textures.bsa"), root.join("Pack.BSA")]
    );
    assert!(inventory.case_twins.is_empty());

    // An unlisted/missing directory fails with a detail naming the root.
    let missing = root.join("missing");
    let err = scan_mod_root(&missing, &rules, &|| false).unwrap_err();
    match err {
        ModRootScanStop::Failed(detail) => {
            assert!(detail.contains(&missing.display().to_string()), "{detail}");
        }
        ModRootScanStop::Cancelled => panic!("expected Failed, got Cancelled"),
    }
}

#[test]
fn scan_skips_non_unicode_and_leading_dot_names() {
    let root = scratch_dir("scan-non-unicode-and-leading-dot");
    let mut cleanup = PathCleanup::default();

    // Unpaired UTF-16 surrogates, both with matching extensions and unrelated.
    for wide in [
        &[b'b' as u16, 0xD800][..],
        &[
            b'p' as u16,
            0xD800,
            b'.' as u16,
            b'e' as u16,
            b's' as u16,
            b'p' as u16,
        ][..],
        &[
            b'a' as u16,
            0xD800,
            b'.' as u16,
            b'b' as u16,
            b's' as u16,
            b'a' as u16,
        ][..],
    ] {
        let bad = cleanup.track(root.join(OsString::from_wide(wide)));
        std::fs::write(&bad, b"non-unicode bytes").unwrap();
    }

    // Leading-dot names must be ignored everywhere.
    for name in [".esp", ".bsa", "Valid.esp", "Valid.bsa"] {
        std::fs::write(root.join(name), b"bytes").unwrap();
    }

    let rules = ArchiveRules::get(Game::Sse);
    let inventory = scan_mod_root(&root, &rules, &|| false).expect("scan succeeds");

    assert_eq!(full_paths(&inventory.plugins), [root.join("Valid.esp")]);
    assert_eq!(full_paths(&inventory.archives), [root.join("Valid.bsa")]);
    assert!(inventory.case_twins.is_empty());
}

#[test]
fn scan_groups_case_twins_on_raw_on_disk_names() {
    let rules = ArchiveRules::get(Game::Sse);

    // Counter-equivalent names like `Mod01.bsa` and `Mod1.bsa` are distinct
    // on-disk files and must never alias into a case-twin group.
    let ordinary = scratch_dir("scan-raw-counter-names");
    for name in ["Mod01.bsa", "Mod1.bsa", "Mod01.esp", "Mod1.esp"] {
        std::fs::write(ordinary.join(name), b"bytes").unwrap();
    }
    let inventory = scan_mod_root(&ordinary, &rules, &|| false).expect("scan succeeds");
    assert_eq!(inventory.plugins.len(), 2);
    assert_eq!(inventory.archives.len(), 2);
    assert!(
        inventory.case_twins.is_empty(),
        "distinct counter spellings must not alias: {:?}",
        inventory.case_twins
    );

    let Some(cs_root) = case_sensitive_scratch_dir("scan-case-twins") else {
        return;
    };
    for name in [
        "Foo.esp",
        "foo.ESP",
        "Old.bsa",
        "OLD.BSA",
        "Mod01.bsa",
        "Mod1.bsa",
        ".esp",
        ".ESP",
        ".bsa",
        ".BSA",
        "Readme.txt",
        "readme.txt",
    ] {
        std::fs::write(cs_root.join(name), b"bytes").unwrap();
    }
    std::fs::create_dir(cs_root.join("FOO.esp")).unwrap();

    let inventory = scan_mod_root(&cs_root, &rules, &|| false).expect("scan succeeds");
    assert_eq!(
        inventory.case_twins,
        vec![
            vec!["Foo.esp".to_owned(), "foo.ESP".to_owned()],
            vec!["OLD.BSA".to_owned(), "Old.bsa".to_owned()],
        ]
    );
}

#[test]
fn scan_skips_directory_junctions_and_dangling_junctions() {
    let parent = scratch_dir("scan-directory-junctions");
    let root = parent.join("mod");
    let target = parent.join("real-dir");
    let gone = parent.join("gone-dir");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    std::fs::create_dir_all(&gone).unwrap();

    let mut cleanup = PathCleanup::default();
    std::fs::write(root.join("Real.esp"), b"plugin").unwrap();
    std::fs::write(root.join("Real.bsa"), b"archive").unwrap();
    junction(&cleanup.track(root.join("Folder.esp")), &target);
    junction(&cleanup.track(root.join("Folder.bsa")), &target);
    junction(&cleanup.track(root.join("Dangling.esp")), &gone);
    junction(&cleanup.track(root.join("Dangling.bsa")), &gone);
    std::fs::remove_dir(&gone).unwrap();

    let rules = ArchiveRules::get(Game::Sse);
    let inventory = scan_mod_root(&root, &rules, &|| false).expect("scan succeeds");

    assert_eq!(full_paths(&inventory.plugins), [root.join("Real.esp")]);
    assert_eq!(full_paths(&inventory.archives), [root.join("Real.bsa")]);
    assert!(inventory.case_twins.is_empty());

    // A junction whose name differs only in case from a real plugin must not
    // trigger a false CaseTwinNames group.
    if let Some(cs_root) = case_sensitive_scratch_dir("scan-junction-case-twin") {
        std::fs::write(cs_root.join("Folder.esp"), b"real plugin").unwrap();
        junction(&cleanup.track(cs_root.join("folder.esp")), &target);
        let inventory = scan_mod_root(&cs_root, &rules, &|| false).expect("scan succeeds");
        assert!(
            inventory.case_twins.is_empty(),
            "junction must not join case twins: {:?}",
            inventory.case_twins
        );
    }
}

#[test]
fn scan_follows_file_symlinks_and_skips_directory_and_dangling_symlinks() {
    let parent = scratch_dir("scan-file-symlinks");
    let root = parent.join("mod");
    let target_dir = parent.join("target-dir");
    let target_plugin = parent.join("plugin.bin");
    let target_archive = parent.join("archive.bin");
    let missing_target = parent.join("missing.bin");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(&target_plugin, b"linked plugin").unwrap();
    std::fs::write(&target_archive, b"linked archive").unwrap();

    let mut cleanup = PathCleanup::default();
    let linked_plugin = cleanup.track(root.join("Linked.esp"));
    if std::os::windows::fs::symlink_file(&target_plugin, &linked_plugin).is_err() {
        eprintln!("skipped: file symlinks are unavailable on this host");
        return;
    }
    let linked_archive = cleanup.track(root.join("Linked.bsa"));
    std::os::windows::fs::symlink_file(&target_archive, &linked_archive).unwrap();
    let dangling_plugin = cleanup.track(root.join("Dangling.esp"));
    std::os::windows::fs::symlink_file(&missing_target, &dangling_plugin).unwrap();
    let dangling_archive = cleanup.track(root.join("Dangling.bsa"));
    std::os::windows::fs::symlink_file(&missing_target, &dangling_archive).unwrap();
    let dir_link = cleanup.track(root.join("DirLink.esp"));
    std::os::windows::fs::symlink_dir(&target_dir, &dir_link).unwrap();

    let rules = ArchiveRules::get(Game::Sse);
    let inventory = scan_mod_root(&root, &rules, &|| false).expect("scan succeeds");

    assert_eq!(full_paths(&inventory.plugins), [linked_plugin]);
    assert_eq!(full_paths(&inventory.archives), [linked_archive]);
    assert!(inventory.case_twins.is_empty());
}

#[test]
fn scan_fails_on_unresolvable_matching_link_but_ignores_unrelated_loops() {
    let rules = ArchiveRules::get(Game::Sse);

    // An unrelated looping junction and a leading-dot looping junction must
    // never be stat'd, so the scan succeeds and finds the real plugin.
    let parent = scratch_dir("scan-unrelated-loop");
    let root = parent.join("mod");
    std::fs::create_dir_all(&root).unwrap();
    let mut cleanup = PathCleanup::default();

    std::fs::write(root.join("Valid.esp"), b"plugin").unwrap();
    let unrelated_a = cleanup.track(root.join("UnrelatedLink"));
    let unrelated_b = cleanup.track(parent.join("unrelated-hop"));
    junction(&unrelated_a, &unrelated_b);
    junction(&unrelated_b, &unrelated_a);

    let dot_a = cleanup.track(root.join(".esp"));
    let dot_b = cleanup.track(parent.join("dot-hop"));
    junction(&dot_a, &dot_b);
    junction(&dot_b, &dot_a);

    let inventory = scan_mod_root(&root, &rules, &|| false).expect("unrelated loops are ignored");
    assert_eq!(full_paths(&inventory.plugins), [root.join("Valid.esp")]);

    // A looping junction whose name DOES parse as a plugin or Archive fails
    // the scan with an error naming the entry path.
    let matching_a = cleanup.track(root.join("Loop.esp"));
    let matching_b = cleanup.track(parent.join("matching-hop"));
    junction(&matching_a, &matching_b);
    junction(&matching_b, &matching_a);

    let err = scan_mod_root(&root, &rules, &|| false).unwrap_err();
    match err {
        ModRootScanStop::Failed(detail) => {
            assert!(
                detail.contains(&matching_a.display().to_string()),
                "{detail}"
            );
        }
        ModRootScanStop::Cancelled => panic!("expected Failed, got Cancelled"),
    }
}

#[test]
fn scan_observes_cancellation_before_listing_and_between_entries() {
    let root = scratch_dir("scan-cancellation");
    for index in 0..5 {
        std::fs::write(root.join(format!("mod{index}.esp")), b"plugin").unwrap();
    }
    let rules = ArchiveRules::get(Game::Sse);

    // Already cancelled before listing returns Cancelled even for a missing root.
    assert_eq!(
        scan_mod_root(&root.join("missing"), &rules, &|| true),
        Err(ModRootScanStop::Cancelled)
    );

    // Mid-scan cancellation stops promptly between entries rather than
    // finishing the whole directory.
    let polls = Cell::new(0usize);
    let result = scan_mod_root(&root, &rules, &|| {
        let next = polls.get() + 1;
        polls.set(next);
        next >= 3
    });
    assert_eq!(result, Err(ModRootScanStop::Cancelled));
    assert_eq!(polls.get(), 3);
}
