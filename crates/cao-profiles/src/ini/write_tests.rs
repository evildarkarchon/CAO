//! Loading and saving through the filesystem, and round trips of the shipped
//! `profiles/`.

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{IniError, IniFile, Value};

const SHIPPED: [&str; 7] = [
    "common.ini",
    "FO4/profile.ini",
    "FO4/settings.ini",
    "SSE/profile.ini",
    "SSE/settings.ini",
    "TES5/profile.ini",
    "TES5/settings.ini",
];

/// A fresh scratch directory under the system temporary directory, removed on
/// drop. `CARGO_TARGET_TMPDIR` is set only for integration tests.
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(name: &str) -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join("cao-profiles-unit")
            .join(format!("{name}-{}-{sequence}", std::process::id()));
        // A missing directory is the expected case; anything else surfaces in create_dir_all.
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn shipped_profiles() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles")
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_as_crlf(path: &Path) -> Vec<u8> {
    let text = String::from_utf8(read(path)).expect("shipped INI files are ASCII");
    text.replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .into_bytes()
}

fn show(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            b'\r' => "\\r".to_owned(),
            b'\n' => "\\n\n".to_owned(),
            0x20..=0x7E => (b as char).to_string(),
            _ => format!("<{b:02X}>"),
        })
        .collect()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn shipped_profiles_load_without_format_errors_and_rewrite_unchanged() {
    for name in SHIPPED {
        let original = read_as_crlf(&shipped_profiles().join(name));
        let ini = IniFile::parse(&original);

        assert_eq!(ini.format_error(), None, "{name}");
        assert!(
            ini.to_bytes() == original,
            "{name} rewrote as:\n{}",
            show(&ini.to_bytes())
        );
    }
}

#[test]
fn the_tes5_profile_reads_as_tes5() {
    let ini = IniFile::load(&shipped_profiles().join("TES5/profile.ini")).unwrap();

    assert_eq!(ini.value("BSA/bsaGame").to_i32(), 3);
    assert!(ini.value("BSA/bsaEnabled").to_bool());
    assert_eq!(
        ini.value("BSA/maxBsaUncompressedSize").to_qstring(),
        "2104533975.04"
    );
    assert_eq!(ini.value("Meshes/meshesFileVersion").to_i32(), 335675399);
    assert_eq!(ini.value("Meshes/meshesStream").to_u32(), 83);
    assert_eq!(ini.value("Meshes/meshesUser").to_u32(), 12);
    assert!(ini.value("Meshes/meshesEnabled").to_bool());
    assert!(!ini.value("Animations/animationsEnabled").to_bool());
    assert_eq!(ini.value("Textures/texturesFormat").to_i32(), 77);
    assert_eq!(
        ini.value("Textures/texturesUnwantedFormats").list_entries(),
        Some(vec![Value::from("98"), Value::from("99")])
    );
    assert!(!ini.value("Textures/texturesConvertTga").to_bool());
}

#[test]
fn the_fo4_unwanted_formats_keep_their_order() {
    let ini = IniFile::load(&shipped_profiles().join("FO4/profile.ini")).unwrap();

    assert_eq!(
        ini.value("Textures/texturesUnwantedFormats").list_entries(),
        Some(vec![
            Value::from("86"),
            Value::from("85"),
            Value::from("115")
        ])
    );
}

#[test]
fn a_one_element_unwanted_formats_list_survives_save_and_load() {
    let dir = ScratchDir::new("one_element_list");
    let path = dir.join("profile.ini");
    std::fs::write(&path, read(&shipped_profiles().join("TES5/profile.ini"))).unwrap();

    let mut ini = IniFile::load(&path).unwrap();
    ini.set("Textures/texturesUnwantedFormats", Value::int_list(&[85]));
    ini.save(&path).unwrap();

    let reloaded = IniFile::load(&path).unwrap();
    assert_eq!(
        reloaded
            .value("Textures/texturesUnwantedFormats")
            .list_entries(),
        Some(vec![Value::from("85")])
    );
    let saved = String::from_utf8(read(&path)).unwrap();
    assert!(saved.contains("texturesUnwantedFormats=85\r\n"), "{saved}");

    // And an emptied list writes an empty scalar and stays empty on reload.
    let mut ini = reloaded;
    ini.set("Textures/texturesUnwantedFormats", Value::int_list(&[]));
    ini.save(&path).unwrap();
    let saved = String::from_utf8(read(&path)).unwrap();
    assert!(saved.contains("texturesUnwantedFormats=\r\n"), "{saved}");
    let reloaded = IniFile::load(&path).unwrap();
    assert_eq!(
        reloaded
            .value("Textures/texturesUnwantedFormats")
            .list_entries(),
        Some(Vec::new())
    );
}

#[test]
fn unknown_keys_survive_a_save() {
    let dir = ScratchDir::new("unknown_keys");
    let path = dir.join("settings.ini");
    std::fs::write(
        &path,
        b"[BSA]\r\nbBsaLeastBSA=false\r\nbBsaExtract=true\r\n\r\n[Mystery]\r\nkeep=\"a, b\"\r\n",
    )
    .unwrap();

    let mut ini = IniFile::load(&path).unwrap();
    ini.set("BSA/bBsaExtract", false);
    ini.set("BSA/bBsaMergeIncomp", true);
    ini.save(&path).unwrap();

    assert_eq!(
        read(&path),
        b"[BSA]\r\nbBsaLeastBSA=false\r\nbBsaExtract=false\r\nbBsaMergeIncomp=true\r\n\r\n[Mystery]\r\nkeep=\"a, b\"\r\n"
    );
}

#[test]
fn saving_rewrites_the_whole_file_with_crlf() {
    let dir = ScratchDir::new("crlf_rewrite");
    let path = dir.join("common.ini");
    std::fs::write(
        &path,
        b"; a comment Qt drops\n[General]\nprofile=SSE\n\n\nbDarkMode=true\n",
    )
    .unwrap();

    let mut ini = IniFile::load(&path).unwrap();
    ini.set("profile", "FO4");
    ini.save(&path).unwrap();

    assert_eq!(
        read(&path),
        b"[General]\r\nprofile=FO4\r\nbDarkMode=true\r\n"
    );
}

#[test]
fn saving_replaces_the_file_and_leaves_no_temporary_behind() {
    let dir = ScratchDir::new("atomic_replace");
    let path = dir.join("profile.ini");
    std::fs::write(
        &path,
        b"old contents that are much longer than the new ones\r\n",
    )
    .unwrap();

    let mut ini = IniFile::new();
    ini.set("BSA/bsaGame", 4);
    ini.save(&path).unwrap();

    assert_eq!(read(&path), b"[BSA]\r\nbsaGame=4\r\n");
    assert_eq!(entries(&dir), ["profile.ini"]);
}

#[test]
fn a_failed_save_keeps_the_old_file_and_cleans_up() {
    let dir = ScratchDir::new("failed_save");
    // A directory where the file should be makes the final rename fail.
    let path = dir.join("profile.ini");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("inside.txt"), b"untouched").unwrap();

    let mut ini = IniFile::new();
    ini.set("BSA/bsaGame", 4);
    let error = ini.save(&path).unwrap_err();

    assert!(matches!(error, IniError::Write { .. }), "{error:?}");
    assert!(error.to_string().contains("profile.ini"), "{error}");
    assert_eq!(entries(&dir), ["profile.ini"]);
    assert_eq!(read(&path.join("inside.txt")), b"untouched");
}

#[test]
fn saving_creates_missing_parent_directories() {
    // QSettings creates the directory before writing, which a new profile relies on.
    let dir = ScratchDir::new("create_parents");
    let path = dir.join("NewProfile").join("profile.ini");

    let mut ini = IniFile::new();
    ini.set("BSA/bsaGame", 5);
    ini.save(&path).unwrap();

    assert_eq!(read(&path), b"[BSA]\r\nbsaGame=5\r\n");
}

#[test]
fn loading_a_missing_file_gives_empty_settings() {
    let dir = ScratchDir::new("missing_file");

    let ini = IniFile::load(&dir.join("absent.ini")).unwrap();

    assert!(ini.entries.is_empty());
    assert_eq!(ini.format_error(), None);
}

#[test]
fn loading_an_unreadable_path_is_an_error() {
    let dir = ScratchDir::new("unreadable");

    let error = IniFile::load(&dir).unwrap_err();

    assert!(matches!(error, IniError::Read { .. }), "{error:?}");
}

#[test]
fn an_empty_file_writes_nothing() {
    assert_eq!(IniFile::new().to_bytes(), b"");
}
