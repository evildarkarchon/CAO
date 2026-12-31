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
        b"; a comment dropped on save\n[General]\nprofile=SSE\n\n\nbDarkMode=true\n",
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
    // Missing parent directories are created before writing, which a new profile relies on.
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

#[test]
fn awkward_string_values_round_trip_as_ascii() {
    let cases: &[(&str, &str, &str)] = &[
        ("empty", "", ""),
        ("semicolon", ";", r#"";""#),
        ("semicolon_in_text", "a;b", r#""a;b""#),
        ("comma", "a, b", r#""a, b""#),
        ("equals", "a=b", r#""a=b""#),
        ("all_quote_triggers", "a;b,c=d", r#""a;b,c=d""#),
        ("double_quotes", r#"say "hi""#, r#"say \"hi\""#),
        ("backslashes", r"a\b\", r"a\\b\\"),
        ("quotes_and_semicolon", r#""a;b""#, r#""\"a;b\"""#),
        ("comma_and_trailing_backslash", r"a,b\", r#""a,b\\""#),
        (
            "named_control_escapes",
            "\x07\x08\x0c\n\r\t\x0b",
            r"\a\b\f\n\r\t\v",
        ),
        (
            "unnamed_control_escapes",
            "\x01\x1b\x1f\x7f",
            r"\x1\x1b\x1f\x7f",
        ),
        ("nul_only", "\0", r"@String(\0)"),
        ("nul_before_non_hex", "a\0g", r"@String(a\0g)"),
        ("nul_before_hex_letter", "a\0b", r"@String(a\0\x62)"),
        ("nul_before_zero", "a\x000", r"@String(a\0\x30)"),
        ("nul_before_hex_run", "a\x009A", r"@String(a\0\x39\x41)"),
        (
            "nul_with_spaces_and_quote_triggers",
            " \0;a,b=c ",
            r#""@String( \0;a,b=c )""#,
        ),
        ("leading_space", " leading", r#"" leading""#),
        ("trailing_space", "trailing ", r#""trailing ""#),
        ("both_spaces", " both ", r#"" both ""#),
        ("single_space", " ", r#"" ""#),
        ("leading_tab", "\tleading", r"\tleading"),
        ("trailing_tab", "trailing\t", r"trailing\t"),
        ("both_tabs", "\tboth\t", r"\tboth\t"),
        (
            "mixed_spaces_and_tabs",
            " \t mixed \t ",
            r#"" \t mixed \t ""#,
        ),
        ("tab_then_space", "\t ", r#""\t ""#),
        ("space_then_tab", " \t", r#"" \t""#),
        ("bmp_latin1_accent", "Café", r"Caf\xe9"),
        ("bmp_accent_then_hex_a", "éa", r"\xe9\x61"),
        ("bmp_accent_then_hex_run", "éF09z", r"\xe9\x46\x30\x39z"),
        ("bmp_cjk", "日本語", r"\x65e5\x672c\x8a9e"),
        (
            "bmp_cjk_then_hex_run",
            "日本語a0g",
            r"\x65e5\x672c\x8a9e\x61\x30g",
        ),
        ("astral_emoji", "😀", r"\xd83d\xde00"),
        (
            "astral_emoji_then_hex_run",
            "😀0fZ",
            r"\xd83d\xde00\x30\x66Z",
        ),
        ("control_then_hex_run", "\x01a0F", r"\x1\x61\x30\x46"),
        ("del_then_digit", "\x7f9", r"\x7f\x39"),
        ("at_only", "@", "@@"),
        ("at_prefix", "@foo", "@@foo"),
        ("double_at_prefix", "@@double", "@@@double"),
        ("literal_at_invalid", "@Invalid()", "@@Invalid()"),
        ("literal_at_variant", "@Variant(abc)", "@@Variant(abc)"),
        ("literal_at_string", "@String(hi)", "@@String(hi)"),
        ("literal_at_byte_array", "@ByteArray(x)", "@@ByteArray(x)"),
        ("literal_at_unknown_tag", "@Foo(bar)", "@@Foo(bar)"),
        ("at_prefix_with_semicolon", "@a;b", r#""@@a;b""#),
        ("at_prefix_with_nul", "@\0", r"@String(@\0)"),
        (
            "at_string_literal_with_nul",
            "@String(a\0b)",
            r"@String(@String(a\0\x62))",
        ),
    ];

    for &(label, input, expected_wire) in cases {
        let mut ini = IniFile::new();
        ini.set("S/k", input);

        let bytes = ini.to_bytes();
        assert!(
            bytes.is_ascii(),
            "{label}: output was not ASCII: {}",
            show(&bytes)
        );
        let expected_bytes = format!("[S]\r\nk={expected_wire}\r\n");
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            expected_bytes,
            "{label}: unexpected wire format"
        );

        let reloaded = IniFile::parse(&bytes);
        assert_eq!(
            reloaded.format_error(),
            None,
            "{label}: format error on reload"
        );
        assert_eq!(
            reloaded.value("S/k").to_qstring(),
            input,
            "{label}: string value did not round-trip"
        );
        let expected_value = if input.contains('\0') {
            Value::Encoded(format!("@String({input})"))
        } else {
            Value::String(input.to_owned())
        };
        assert_eq!(
            reloaded.value("S/k"),
            &expected_value,
            "{label}: value variant"
        );
        assert_eq!(
            reloaded.to_bytes(),
            bytes,
            "{label}: second save was not idempotent"
        );
    }
}

#[test]
fn invalid_encoded_and_list_values_round_trip_unchanged() {
    let legacy_variant_85 =
        Value::Encoded("@Variant(\0\0\0\t\0\0\0\x01\0\0\0\x02\0\0\0U)".to_owned());
    let cases: Vec<(&str, Value, &str)> = vec![
        ("invalid", Value::Invalid, "@Invalid()"),
        (
            "legacy_variant_int_list",
            legacy_variant_85.clone(),
            r"@Variant(\0\0\0\t\0\0\0\x1\0\0\0\x2\0\0\0U)",
        ),
        (
            "variant_with_quote_triggers",
            Value::Encoded("@Variant(a, b; c=d)".to_owned()),
            r#""@Variant(a, b; c=d)""#,
        ),
        (
            "byte_array_with_nul",
            Value::Encoded("@ByteArray(raw\0data)".to_owned()),
            r"@ByteArray(raw\0\x64\x61ta)",
        ),
        (
            "rect",
            Value::Encoded("@Rect(1 2 3 4)".to_owned()),
            "@Rect(1 2 3 4)",
        ),
        (
            "size",
            Value::Encoded("@Size(10 20)".to_owned()),
            "@Size(10 20)",
        ),
        (
            "point",
            Value::Encoded("@Point(5 6)".to_owned()),
            "@Point(5 6)",
        ),
        (
            "datetime",
            Value::Encoded("@DateTime(2026-01-01)".to_owned()),
            "@DateTime(2026-01-01)",
        ),
        (
            "list_with_awkward_elements",
            Value::List(vec![
                Value::from("a, b"),
                Value::from(" c "),
                Value::from("d;e=f"),
                Value::from("@tag"),
                Value::from("Café0a"),
                Value::Invalid,
                legacy_variant_85,
            ]),
            r#""a, b", " c ", "d;e=f", @@tag, Caf\xe9\x30\x61, @Invalid(), @Variant(\0\0\0\t\0\0\0\x1\0\0\0\x2\0\0\0U)"#,
        ),
        (
            "list_with_trailing_empty_element",
            Value::List(vec![Value::from("x"), Value::from("")]),
            "x, ",
        ),
    ];

    for (label, value, expected_wire) in cases {
        let mut ini = IniFile::new();
        ini.set("S/k", value.clone());

        let bytes = ini.to_bytes();
        assert!(bytes.is_ascii(), "{label}: output was not ASCII");
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            format!("[S]\r\nk={expected_wire}\r\n"),
            "{label}: unexpected wire format"
        );

        let reloaded = IniFile::parse(&bytes);
        assert_eq!(
            reloaded.format_error(),
            None,
            "{label}: format error on reload"
        );
        assert_eq!(
            reloaded.value("S/k"),
            &value,
            "{label}: value did not round-trip"
        );
        if label == "legacy_variant_int_list" {
            assert_eq!(
                reloaded.value("S/k").list_entries(),
                Some(vec![Value::from("85")])
            );
        }
        assert_eq!(
            reloaded.to_bytes(),
            bytes,
            "{label}: second save was not idempotent"
        );
    }
}

#[test]
fn awkward_section_and_key_names_round_trip() {
    let cases: &[(&str, &str, &str, &str)] = &[
        ("plain_root", "plain", "[General]", "plain"),
        (
            "root_punctuation_and_spaces",
            "my key;a=b[1]%20",
            "[General]",
            "my%20key%3Ba%3Db%5B1%5D%2520",
        ),
        (
            "root_literal_backslash",
            r"dir\file",
            "[General]",
            "dir%5Cfile",
        ),
        (
            "root_spaces_and_comment_starters",
            " #; ",
            "[General]",
            "%20%23%3B%20",
        ),
        (
            "root_bmp_and_astral_unicode",
            "café_鍵_🔑",
            "[General]",
            "caf%E9_%U9375_%UD83D%UDD11",
        ),
        (
            "subkeys_with_slashes",
            "Section/a/b/c",
            "[Section]",
            r"a\b\c",
        ),
        (
            "section_and_key_spaces_punctuation",
            "My Section [1]/sub key=1",
            "[My%20Section%20%5B1%5D]",
            "sub%20key%3D1",
        ),
        (
            "section_and_key_unicode_and_slash",
            "Café/鍵/🔑",
            "[Caf%E9]",
            r"%U9375\%UD83D%UDD11",
        ),
        (
            "astral_section_and_punct_key",
            "🔑 Section/a;b,c",
            "[%UD83D%UDD11%20Section]",
            "a%3Bb%2Cc",
        ),
        ("real_general_section", "General/item", "[%General]", "item"),
        (
            "literal_percent_general_section",
            "%General/item",
            "[%25General]",
            "item",
        ),
    ];

    for &(label, full_key, expected_header, expected_key_wire) in cases {
        let mut ini = IniFile::new();
        ini.set(full_key, "ok");

        let bytes = ini.to_bytes();
        assert!(bytes.is_ascii(), "{label}: output was not ASCII");
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            format!("{expected_header}\r\n{expected_key_wire}=ok\r\n"),
            "{label}: unexpected wire format"
        );

        let reloaded = IniFile::parse(&bytes);
        assert_eq!(
            reloaded.format_error(),
            None,
            "{label}: format error on reload"
        );
        assert_eq!(reloaded.entries.len(), 1, "{label}: expected one entry");
        assert_eq!(reloaded.entries[0].key, full_key, "{label}: key spelling");
        assert_eq!(reloaded.value(full_key).to_qstring(), "ok", "{label}");
        assert_eq!(
            reloaded.to_bytes(),
            bytes,
            "{label}: second save was not idempotent"
        );
    }
}

#[test]
fn general_root_and_escaped_general_section_stay_distinct() {
    let mut ini = IniFile::new();
    ini.set("foo", "root");
    ini.set("General/foo", "group");
    ini.set("%General/foo", "percent");
    ini.set("general/bar", "lower");

    let bytes = ini.to_bytes();
    assert_eq!(
        String::from_utf8(bytes.clone()).unwrap(),
        "[General]\r\nfoo=root\r\n\r\n\
         [%General]\r\nfoo=group\r\n\r\n\
         [%25General]\r\nfoo=percent\r\n\r\n\
         [%General]\r\nbar=lower\r\n"
    );

    let reloaded = IniFile::parse(&bytes);
    assert_eq!(reloaded.format_error(), None);
    assert_eq!(reloaded.value("foo").to_qstring(), "root");
    assert_eq!(reloaded.value("General/foo").to_qstring(), "group");
    assert_eq!(reloaded.value("%General/foo").to_qstring(), "percent");
    assert_eq!(reloaded.value("general/bar").to_qstring(), "lower");
    assert_eq!(reloaded.value("General/bar").to_qstring(), "lower");
    assert!(reloaded.get("bar").is_none());
}
