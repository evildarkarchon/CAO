//! Plugin and Archive name parsing, ordering, rendering, and directory listing.

mod common;

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use cao_archive_rules::{ArchiveName, ArchiveRules, Game, NameKind, list_archives, list_plugins};

fn plugin(game: Game, path: &str) -> Option<ArchiveName> {
    ArchiveName::make(Path::new(path), &ArchiveRules::get(game), NameKind::Plugin)
}

fn archive(game: Game, path: &str) -> Option<ArchiveName> {
    ArchiveName::make(Path::new(path), &ArchiveRules::get(game), NameKind::Archive)
}

#[test]
fn a_simple_plugin_name_has_no_suffix_or_counter() {
    let plug = plugin(Game::Sse, "C:/SomeDir/Requiem.esp").unwrap();
    assert_eq!(plug.dir, Path::new("C:/SomeDir"));
    assert_eq!(plug.name, "Requiem");
    assert_eq!(plug.suffix, "");
    assert_eq!(plug.ext, ".esp");
    assert_eq!(plug.counter, None);
    assert_eq!(plug.kind, NameKind::Plugin);
    assert!(plugin(Game::Sse, "").is_none());
}

#[test]
fn digits_may_come_before_or_after_the_suffix() {
    let after = archive(Game::Sse, "C:/SomeDir/Requiem - Textures01.bsa").unwrap();
    let before = archive(Game::Sse, "C:/SomeDir/Requiem01 - Textures.bsa").unwrap();
    assert_eq!(after.name, "Requiem");
    assert_eq!(after.suffix, "Textures");
    assert_eq!(after.counter, Some(1));
    assert_eq!(after.ext, ".bsa");
    assert_eq!(before.name, "Requiem");
    assert_eq!(before.counter, Some(1));
}

#[test]
fn only_trailing_digits_and_the_last_known_suffix_are_parsed() {
    let plug = archive(
        Game::Sse,
        "C:/AnotherSomeDir/Requiem01 - Enhancement - Textures.bsa",
    )
    .unwrap();
    assert_eq!(plug.name, "Requiem01 - Enhancement");
    assert_eq!(plug.suffix, "Textures");
    assert_eq!(plug.counter, None);

    let plug = archive(Game::Sse, "C:/AnotherSomeDir/Requiem - Enhancement01.bsa").unwrap();
    assert_eq!(plug.name, "Requiem - Enhancement");
    assert_eq!(plug.suffix, "");
    assert_eq!(plug.counter, Some(1));
}

#[test]
fn an_unknown_suffix_stays_part_of_the_name() {
    let plug = plugin(Game::Fo4, "C:/Mk. II - Frag.esp").unwrap();
    assert_eq!(plug.name, "Mk. II - Frag");
    assert_eq!(plug.suffix, "");
    assert_eq!(plug.counter, None);
    // Suffixes match case-sensitively.
    let plug = archive(Game::Sse, "C:/Foo - textures.bsa").unwrap();
    assert_eq!(plug.name, "Foo - textures");
    assert_eq!(plug.suffix, "");
    // TES5 has no suffixes at all.
    let plug = archive(Game::Tes5, "C:/Foo - Textures.bsa").unwrap();
    assert_eq!(plug.name, "Foo - Textures");
    assert_eq!(plug.suffix, "");
}

#[test]
fn a_counter_takes_every_trailing_digit() {
    let plug = plugin(Game::Fo4, "some_dir/Colt 6520.esp").unwrap();
    assert_eq!(plug.name, "Colt ");
    assert_eq!(plug.counter, Some(6520));
    let plug = plugin(Game::Fo4, "some_dir/Colt. 6520.esp").unwrap();
    assert_eq!(plug.name, "Colt. ");
    assert_eq!(plug.counter, Some(6520));
}

#[test]
fn a_counter_too_large_for_u32_stays_part_of_the_name() {
    let plug = plugin(Game::Sse, "Mod99999999999.esp").unwrap();
    assert_eq!(plug.name, "Mod99999999999");
    assert_eq!(plug.counter, None);
}

/// Mods ship `Mod.ESP` and `Mod.BSA`, which Windows and the games load, so
/// extensions match ignoring case and keep their spelling for the round trip.
#[test]
fn extensions_match_ignoring_case_and_keep_their_spelling() {
    let plug = plugin(Game::Sse, "C:/Mod.ESP").unwrap();
    assert_eq!(plug.ext, ".ESP");
    assert_eq!(plug.full_path(), Path::new("C:/Mod.ESP"));
    let packed = archive(Game::Sse, "C:/Mod - Textures.BSA").unwrap();
    assert_eq!(packed.suffix, "Textures");
    assert_eq!(packed.full_path(), Path::new("C:/Mod - Textures.BSA"));
    assert!(plugin(Game::Sse, "C:/Mod.EsM").is_some());
    // Other games' extensions are still not this game's, in any case.
    assert!(plugin(Game::Tes5, "C:/Mod.esl").is_none());
    assert!(plugin(Game::Tes5, "C:/Mod.ESL").is_none());
    assert!(archive(Game::Sse, "C:/Mod.ba2").is_none());
    assert!(archive(Game::Fo4, "C:/Mod - Main.ba2").is_some());
}

#[test]
fn names_re_render_with_the_counter_before_the_suffix() {
    let plug = archive(Game::Sse, "C:/Mods/Foo - Textures2.bsa").unwrap();
    assert_eq!(plug.full_name(), "Foo2 - Textures");
    assert_eq!(plug.full_path(), Path::new("C:/Mods/Foo2 - Textures.bsa"));
    // A counter loses its leading zeros.
    let plug = archive(Game::Sse, "C:/Mods/Requiem - Textures01.bsa").unwrap();
    assert_eq!(
        plug.full_path(),
        Path::new("C:/Mods/Requiem1 - Textures.bsa")
    );
    let plug = archive(Game::Fo4, "C:/Mods/Foo - Main.ba2").unwrap();
    assert_eq!(plug.full_path(), Path::new("C:/Mods/Foo - Main.ba2"));
}

/// An all-digit stem stays the name with no counter, so it renders back
/// unchanged: leading zeros included, so `01.esp`'s Archive is `01.bsa`, which
/// that plugin loads.
#[test]
fn an_all_digit_stem_stays_the_name() {
    let plug = plugin(Game::Sse, "C:/Mods/2.esp").unwrap();
    assert_eq!(plug.name, "2");
    assert_eq!(plug.counter, None);
    assert_eq!(plug.full_path(), Path::new("C:/Mods/2.esp"));

    let plug = plugin(Game::Sse, "C:/Mods/01.esp").unwrap();
    assert_eq!(plug.name, "01");
    assert_eq!(plug.counter, None);
    let mut archive_name = plug.clone();
    archive_name.ext = ".bsa".to_owned();
    assert_eq!(archive_name.full_path(), Path::new("C:/Mods/01.bsa"));

    let plug = archive(Game::Sse, "C:/Mods/2 - Textures.bsa").unwrap();
    assert_eq!(plug.name, "2");
    assert_eq!(plug.suffix, "Textures");
    assert_eq!(plug.counter, None);
    assert_eq!(plug.full_path(), Path::new("C:/Mods/2 - Textures.bsa"));

    // Planning's fallback names append a counter to the stem.
    let mut numbered = plug;
    numbered.counter = Some(0);
    assert_eq!(numbered.full_path(), Path::new("C:/Mods/20 - Textures.bsa"));

    // A stem that is only a suffix leaves an empty name with no digits.
    let plug = archive(Game::Sse, "C:/Mods/ - Textures.bsa").unwrap();
    assert_eq!(plug.name, "");
    assert_eq!(plug.suffix, "Textures");
    assert_eq!(plug.counter, None);
}

#[test]
fn names_order_by_directory_name_suffix_extension_then_counter() {
    let mut plugins: Vec<_> = ["C:/B.esp", "C:/A.esp", "C:/A.esm", "C:/A1.esp", "C:/A0.esm"]
        .into_iter()
        .map(|path| plugin(Game::Sse, path).unwrap())
        .collect();
    plugins.sort();
    let sorted: Vec<_> = plugins.iter().map(ArchiveName::full_path).collect();
    // `A0.esm` and `A1.esp` parse to name `A`; with equal name and suffix the
    // extension decides, then the counter, where no counter sorts first.
    assert_eq!(
        sorted,
        ["C:/A.esm", "C:/A0.esm", "C:/A.esp", "C:/A1.esp", "C:/B.esp"].map(Path::new)
    );
}

#[test]
fn listing_skips_directories_and_names_of_other_kinds() {
    let dir = common::scratch_dir("archive_name_listing");
    for name in [
        "Mod.esp",
        "Mod.esm",
        "Other.ESP",
        "Mod - Textures.bsa",
        "Mod.ba2",
        "notes.txt",
    ] {
        common::write(&dir, name, b"");
    }
    std::fs::create_dir(dir.join("Folder.esp")).unwrap();
    let rules = ArchiveRules::get(Game::Sse);

    let mut plugins = list_plugins(&dir, &rules).unwrap();
    plugins.sort();
    let plugins: Vec<_> = plugins.iter().map(ArchiveName::full_path).collect();
    // `Other.ESP` is a plugin too, listed under its own spelling.
    assert_eq!(
        plugins,
        [
            dir.join("Mod.esm"),
            dir.join("Mod.esp"),
            dir.join("Other.ESP")
        ]
    );

    let archives = list_archives(&dir, &rules).unwrap();
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].full_path(), dir.join("Mod - Textures.bsa"));
    assert_eq!(archives[0].kind, NameKind::Archive);
}

#[test]
fn parse_classifies_plugins_and_archives_for_each_game() {
    let sse = ArchiveRules::get(Game::Sse);
    let tes5 = ArchiveRules::get(Game::Tes5);
    let fo4 = ArchiveRules::get(Game::Fo4);

    let plug = ArchiveName::parse(Path::new("C:/Mods/Requiem.esp"), &sse).unwrap();
    assert_eq!(plug.dir, Path::new("C:/Mods"));
    assert_eq!(plug.name, "Requiem");
    assert_eq!(plug.suffix, "");
    assert_eq!(plug.ext, ".esp");
    assert_eq!(plug.counter, None);
    assert_eq!(plug.kind, NameKind::Plugin);
    assert_eq!(plug.full_path(), Path::new("C:/Mods/Requiem.esp"));

    let esl = ArchiveName::parse(Path::new("C:/Mods/Light.EsL"), &sse).unwrap();
    assert_eq!(esl.kind, NameKind::Plugin);
    assert_eq!(esl.ext, ".EsL");
    assert_eq!(esl.full_path(), Path::new("C:/Mods/Light.EsL"));

    let bsa = ArchiveName::parse(Path::new("C:/Mods/Requiem - Textures02.BSA"), &sse).unwrap();
    assert_eq!(bsa.dir, Path::new("C:/Mods"));
    assert_eq!(bsa.name, "Requiem");
    assert_eq!(bsa.suffix, "Textures");
    assert_eq!(bsa.ext, ".BSA");
    assert_eq!(bsa.counter, Some(2));
    assert_eq!(bsa.kind, NameKind::Archive);
    assert_eq!(bsa.full_name(), "Requiem2 - Textures");
    assert_eq!(
        bsa.full_path(),
        Path::new("C:/Mods/Requiem2 - Textures.BSA")
    );

    // TES5 recognizes .esm/.esp/.bsa, not .esl or .ba2.
    assert_eq!(
        ArchiveName::parse(Path::new("C:/Mods/Skyrim.ESM"), &tes5).map(|n| (n.kind, n.ext)),
        Some((NameKind::Plugin, ".ESM".to_owned()))
    );
    assert_eq!(
        ArchiveName::parse(Path::new("C:/Mods/Skyrim.bsa"), &tes5).map(|n| n.kind),
        Some(NameKind::Archive)
    );
    assert!(ArchiveName::parse(Path::new("C:/Mods/Light.esl"), &tes5).is_none());
    assert!(ArchiveName::parse(Path::new("C:/Mods/Mod.ba2"), &tes5).is_none());

    // FO4 recognizes .esl/.esm/.esp/.ba2, not .bsa.
    let ba2 = ArchiveName::parse(Path::new("C:/Mods/Mod - Main.BA2"), &fo4).unwrap();
    assert_eq!(ba2.kind, NameKind::Archive);
    assert_eq!(ba2.suffix, "Main");
    assert_eq!(ba2.ext, ".BA2");
    assert!(ArchiveName::parse(Path::new("C:/Mods/Mod.bsa"), &fo4).is_none());

    // Unrecognized extensions and empty paths return None.
    assert!(ArchiveName::parse(Path::new("C:/Mods/readme.txt"), &sse).is_none());
    assert!(ArchiveName::parse(Path::new("C:/Mods/NoExtension"), &sse).is_none());
    assert!(ArchiveName::parse(Path::new(""), &sse).is_none());
}

#[test]
fn parse_rejects_leading_dot_and_dot_directory_names() {
    let sse = ArchiveRules::get(Game::Sse);
    let fo4 = ArchiveRules::get(Game::Fo4);

    for path in [
        ".esp",
        ".ESP",
        ".esm",
        ".esl",
        ".bsa",
        ".BSA",
        "C:/Mods/.esp",
        "C:/Mods/.ESP",
        "C:/Mods/.bsa",
        "C:/Mods/.BSA",
        ".",
        "..",
        "C:/Mods/..",
    ] {
        assert!(
            ArchiveName::parse(Path::new(path), &sse).is_none(),
            "expected None for `{path}` under SSE"
        );
    }

    for path in [".ba2", ".BA2", "C:/Mods/.ba2", "C:/Mods/.esp"] {
        assert!(
            ArchiveName::parse(Path::new(path), &fo4).is_none(),
            "expected None for `{path}` under FO4"
        );
    }
}

#[test]
fn parse_rejects_non_unicode_file_names() {
    let sse = ArchiveRules::get(Game::Sse);

    // Unpaired UTF-16 surrogates in the file name, with and without a matching extension.
    let bad_plugin = OsString::from_wide(&[
        b'm' as u16,
        0xD800,
        b'.' as u16,
        b'e' as u16,
        b's' as u16,
        b'p' as u16,
    ]);
    let bad_archive = OsString::from_wide(&[
        b'm' as u16,
        0xD800,
        b'.' as u16,
        b'b' as u16,
        b's' as u16,
        b'a' as u16,
    ]);
    let bad_bare = OsString::from_wide(&[b'x' as u16, 0xD800]);

    assert!(ArchiveName::parse(Path::new(&bad_plugin), &sse).is_none());
    assert!(ArchiveName::parse(&PathBuf::from("C:/Mods").join(&bad_plugin), &sse).is_none());
    assert!(ArchiveName::parse(&PathBuf::from("C:/Mods").join(&bad_archive), &sse).is_none());
    assert!(ArchiveName::parse(&PathBuf::from("C:/Mods").join(&bad_bare), &sse).is_none());

    // A non-Unicode parent directory does not stop a valid Unicode file name from parsing.
    let non_unicode_dir = PathBuf::from("C:/Mods").join(&bad_bare);
    let parsed = ArchiveName::parse(&non_unicode_dir.join("Valid.esp"), &sse).unwrap();
    assert_eq!(parsed.dir, non_unicode_dir);
    assert_eq!(parsed.name, "Valid");
    assert_eq!(parsed.ext, ".esp");
    assert_eq!(parsed.kind, NameKind::Plugin);
}
