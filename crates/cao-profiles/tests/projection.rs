//! Pure-Rust Profile-to-Core projections: Archive Rules, Profile Capabilities,
//! and single-read Preparing assembly of a Selected Profile.

mod common;

use cao_archive_rules::{ArchiveVersion, Game};
use cao_core::routing::{ProfileCapabilities, ProfileCapability};
use cao_profiles::{
    ArchiveSize, PreparedProfile, Profile, ProfileError, ProfileSettings, Profiles,
};
use common::{copy_of_shipped, scratch_dir, shipped_app_dir, size};

/// The shipped SSE Profile's settings as a valid baseline for tweaking
/// individual fields in tests.
fn base_settings() -> ProfileSettings {
    Profiles::new(&shipped_app_dir())
        .open("SSE")
        .load_settings()
        .unwrap()
}

#[test]
fn archive_rules_without_a_given_size_use_each_games_default_archive_limit() {
    let cases = [
        (
            Game::Tes5,
            ArchiveVersion::Tes5,
            ".bsa",
            2_097_152_000,
            Some(2_147_483_648),
        ),
        (
            Game::Sse,
            ArchiveVersion::Sse,
            ".bsa",
            2_097_152_000,
            Some(2_147_483_648),
        ),
        (Game::Fo4, ArchiveVersion::Fo4, ".ba2", 4_194_304_000, None),
    ];

    for (game, format, extension, limit, cap) in cases {
        let settings = ProfileSettings {
            bsa_game: game,
            max_bsa_uncompressed_size: ArchiveSize::NOT_GIVEN,
            ..base_settings()
        };

        let rules = settings.archive_rules();

        assert_eq!(rules.game, game, "{game:?}");
        assert_eq!(rules.format, format, "{game:?}");
        assert_eq!(rules.extension, extension, "{game:?}");
        assert_eq!(rules.archive_limit(), limit, "{game:?}");
        assert_eq!(rules.size_cap(), cap, "{game:?}");
    }
}

#[test]
fn archive_rules_apply_an_explicit_archive_size_and_clamp_at_the_games_size_cap() {
    let bsa_cap = 2_147_483_648;
    let eight_gib = 8 * 1024 * 1024 * 1024;
    let cases = [
        // Below default: honoured verbatim.
        (Game::Tes5, 1_000, 1_000),
        (Game::Sse, 512 * 1024 * 1024, 512 * 1024 * 1024),
        (Game::Fo4, 100 * 1024 * 1024, 100 * 1024 * 1024),
        // At the BSA 2 GiB cap: honoured verbatim.
        (Game::Tes5, bsa_cap, bsa_cap),
        (Game::Sse, bsa_cap, bsa_cap),
        // Past the BSA 2 GiB cap: clamped to 2 GiB for TES5 and SSE.
        (Game::Tes5, bsa_cap + 1, bsa_cap),
        (Game::Sse, eight_gib, bsa_cap),
        // FO4 has no Archive Size Cap: sizes past 4000 MiB stay verbatim.
        (Game::Fo4, eight_gib, eight_gib),
        (Game::Fo4, u64::MAX, u64::MAX),
    ];

    for (game, requested, expected_limit) in cases {
        let settings = ProfileSettings {
            bsa_game: game,
            max_bsa_uncompressed_size: size(requested),
            ..base_settings()
        };

        assert_eq!(
            settings.archive_rules().archive_limit(),
            expected_limit,
            "{game:?} requesting {requested}"
        );
    }
}

#[test]
fn shipped_profiles_derive_their_expected_archive_rules() {
    let profiles = Profiles::new(&shipped_app_dir());
    let cases = [
        ("TES5", Game::Tes5, ".bsa", 2_104_533_975),
        ("SSE", Game::Sse, ".bsa", 2_104_533_975),
        ("FO4", Game::Fo4, ".ba2", 4_187_593_113),
    ];

    for (name, game, extension, limit) in cases {
        let rules = profiles.open(name).load_settings().unwrap().archive_rules();
        assert_eq!(rules.game, game, "{name}");
        assert_eq!(rules.extension, extension, "{name}");
        assert_eq!(rules.archive_limit(), limit, "{name}");
    }
}

#[test]
fn capabilities_map_each_switch_with_mesh_reference_maintenance_under_textures() {
    let all_off = ProfileSettings {
        bsa_enabled: false,
        meshes_enabled: false,
        animations_enabled: false,
        textures_enabled: false,
        ..base_settings()
    };

    assert_eq!(
        all_off.capabilities(),
        ProfileCapabilities::define(".bsa", &[])
    );

    let textures_only = ProfileSettings {
        textures_enabled: true,
        ..all_off.clone()
    };
    assert_eq!(
        textures_only.capabilities(),
        ProfileCapabilities::define(
            ".bsa",
            &[
                ProfileCapability::NativeTextureOptimization,
                ProfileCapability::ConvertibleTextureConversion,
                ProfileCapability::MeshReferenceMaintenance,
            ]
        )
    );

    let meshes_only = ProfileSettings {
        meshes_enabled: true,
        ..all_off.clone()
    };
    assert_eq!(
        meshes_only.capabilities(),
        ProfileCapabilities::define(
            ".bsa",
            &[
                ProfileCapability::StandardMeshOptimization,
                ProfileCapability::TerrainMeshOptimization,
            ]
        )
    );

    let animations_only = ProfileSettings {
        animations_enabled: true,
        ..all_off.clone()
    };
    assert_eq!(
        animations_only.capabilities(),
        ProfileCapabilities::define(".bsa", &[ProfileCapability::AnimationOptimization])
    );

    let archives_only = ProfileSettings {
        bsa_enabled: true,
        ..all_off.clone()
    };
    assert_eq!(
        archives_only.capabilities(),
        ProfileCapabilities::define(
            ".bsa",
            &[
                ProfileCapability::ArchiveExtraction,
                ProfileCapability::ArchiveCreation,
            ]
        )
    );
}

#[test]
fn capabilities_archive_extension_matches_archive_rules_for_each_game() {
    for (game, expected_extension) in [
        (Game::Tes5, ".bsa"),
        (Game::Sse, ".bsa"),
        (Game::Fo4, ".ba2"),
    ] {
        let settings = ProfileSettings {
            bsa_game: game,
            bsa_enabled: false,
            meshes_enabled: false,
            animations_enabled: false,
            textures_enabled: false,
            ..base_settings()
        };

        assert_eq!(
            settings.capabilities(),
            ProfileCapabilities::define(expected_extension, &[]),
            "{game:?}"
        );
        assert_eq!(
            settings.capabilities(),
            ProfileCapabilities::define(settings.archive_rules().extension, &[]),
            "{game:?}"
        );
    }
}

#[test]
fn shipped_profiles_derive_their_expected_capabilities() {
    let profiles = Profiles::new(&shipped_app_dir());

    assert_eq!(
        profiles
            .open("TES5")
            .load_settings()
            .unwrap()
            .capabilities(),
        ProfileCapabilities::define(
            ".bsa",
            &[
                ProfileCapability::NativeTextureOptimization,
                ProfileCapability::ConvertibleTextureConversion,
                ProfileCapability::StandardMeshOptimization,
                ProfileCapability::TerrainMeshOptimization,
                ProfileCapability::ArchiveExtraction,
                ProfileCapability::MeshReferenceMaintenance,
                ProfileCapability::ArchiveCreation,
            ]
        )
    );

    assert_eq!(
        profiles.open("SSE").load_settings().unwrap().capabilities(),
        ProfileCapabilities::define(
            ".bsa",
            &[
                ProfileCapability::NativeTextureOptimization,
                ProfileCapability::ConvertibleTextureConversion,
                ProfileCapability::StandardMeshOptimization,
                ProfileCapability::TerrainMeshOptimization,
                ProfileCapability::AnimationOptimization,
                ProfileCapability::ArchiveExtraction,
                ProfileCapability::MeshReferenceMaintenance,
                ProfileCapability::ArchiveCreation,
            ]
        )
    );

    assert_eq!(
        profiles.open("FO4").load_settings().unwrap().capabilities(),
        ProfileCapabilities::define(
            ".ba2",
            &[
                ProfileCapability::NativeTextureOptimization,
                ProfileCapability::ConvertibleTextureConversion,
                ProfileCapability::ArchiveExtraction,
                ProfileCapability::MeshReferenceMaintenance,
                ProfileCapability::ArchiveCreation,
            ]
        )
    );
}

#[test]
fn load_for_run_assembles_a_prepared_profile_with_per_file_sse_fallback() {
    let app = copy_of_shipped("load-for-run-fallback");
    std::fs::write(
        app.join("profiles/SSE/ignoredMods.txt"),
        "# comment\r\n  Tool   Mod  \r\n\r\n",
    )
    .unwrap();
    std::fs::write(
        app.join("profiles/FO4/FilesToNotPack.txt"),
        "# comment\r\nreadme.txt\r\n  meshes/kept  \r\n",
    )
    .unwrap();
    std::fs::write(
        app.join("profiles/SSE/customHeadparts.txt"),
        "meshes/actors/character/face.nif\r\n",
    )
    .unwrap();

    // FO4 has its own `FilesToNotPack.txt`, and falls back to SSE for
    // `ignoredMods.txt` and `customHeadparts.txt`.
    let PreparedProfile {
        selected,
        archive_rules,
        settings,
        custom_headparts,
    } = Profiles::new(&app).open("FO4").load_for_run().unwrap();

    assert_eq!(
        selected.capabilities(),
        &ProfileCapabilities::define(
            ".ba2",
            &[
                ProfileCapability::NativeTextureOptimization,
                ProfileCapability::ConvertibleTextureConversion,
                ProfileCapability::MeshReferenceMaintenance,
                ProfileCapability::ArchiveExtraction,
                ProfileCapability::ArchiveCreation,
            ]
        )
    );
    assert!(selected.prefers_conversion());
    assert_eq!(selected.ignored_mods(), ["Tool Mod"]);
    assert_eq!(selected.packing_exclusions(), ["readme.txt", "meshes/kept"]);
    assert_eq!(archive_rules.game, Game::Fo4);
    assert_eq!(archive_rules.extension, ".ba2");
    assert_eq!(archive_rules.archive_limit(), 4_187_593_113);
    assert_eq!(settings.bsa_game, Game::Fo4);
    assert!(settings.textures_convert_tga);
    assert_eq!(custom_headparts, ["meshes/actors/character/face.nif"]);
}

#[test]
fn load_for_run_loads_every_shipped_profile_consistently() {
    let profiles = Profiles::new(&shipped_app_dir());
    let sse_ignored = ["Nemesis", "FNIS", "Bodyslide"];

    for (name, game, prefers_conversion) in [
        ("TES5", Game::Tes5, false),
        ("SSE", Game::Sse, true),
        ("FO4", Game::Fo4, true),
    ] {
        let prepared = profiles.open(name).load_for_run().unwrap();
        assert_eq!(prepared.settings.bsa_game, game, "{name}");
        assert_eq!(
            prepared.archive_rules,
            prepared.settings.archive_rules(),
            "{name}"
        );
        assert_eq!(
            prepared.selected.capabilities(),
            &prepared.settings.capabilities(),
            "{name}"
        );
        assert_eq!(
            prepared.selected.prefers_conversion(),
            prefers_conversion,
            "{name}"
        );
        assert_eq!(prepared.selected.ignored_mods(), sse_ignored, "{name}");
        assert_eq!(prepared.selected.packing_exclusions().len(), 9, "{name}");
        assert_eq!(prepared.custom_headparts.len(), 474, "{name}");
    }
}

/// Replaces one `key=value` line in `profile`'s `profile.ini`.
fn edit_profile_ini(profile: &Profile, key: &str, value: &str) {
    let text = String::from_utf8(common::read(&profile.profile_ini())).unwrap();
    let prefix = format!("{key}=");
    assert!(
        text.lines().any(|line| line.starts_with(&prefix)),
        "{key} not found in {}",
        profile.profile_ini().display()
    );
    let edited: Vec<String> = text
        .split("\r\n")
        .map(|line| {
            if line.starts_with(&prefix) {
                format!("{prefix}{value}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    std::fs::write(profile.profile_ini(), edited.join("\r\n")).unwrap();
}

#[test]
fn load_for_run_picks_up_on_disk_edits_on_subsequent_calls() {
    let app = copy_of_shipped("load-for-run-reload");
    let fo4 = Profiles::new(&app).open("FO4");

    let first = fo4.load_for_run().unwrap();
    assert!(first.selected.prefers_conversion());
    assert_eq!(first.archive_rules.extension, ".ba2");

    edit_profile_ini(&fo4, "bsaGame", "4");
    edit_profile_ini(&fo4, "bsaEnabled", "false");
    edit_profile_ini(&fo4, "texturesConvertTga", "false");
    edit_profile_ini(&fo4, "meshesEnabled", "true");
    edit_profile_ini(&fo4, "maxBsaUncompressedSize", "1000");
    std::fs::write(fo4.directory().join("FilesToNotPack.txt"), "keep.txt\r\n").unwrap();
    std::fs::write(
        fo4.directory().join("customHeadparts.txt"),
        "meshes/head.nif\r\n",
    )
    .unwrap();

    let second = fo4.load_for_run().unwrap();

    assert_eq!(
        second.selected.capabilities(),
        &ProfileCapabilities::define(
            ".bsa",
            &[
                ProfileCapability::NativeTextureOptimization,
                ProfileCapability::ConvertibleTextureConversion,
                ProfileCapability::StandardMeshOptimization,
                ProfileCapability::TerrainMeshOptimization,
                ProfileCapability::MeshReferenceMaintenance,
            ]
        )
    );
    assert!(!second.selected.prefers_conversion());
    assert_eq!(second.selected.packing_exclusions(), ["keep.txt"]);
    assert_eq!(second.archive_rules.game, Game::Sse);
    assert_eq!(second.archive_rules.extension, ".bsa");
    assert_eq!(second.archive_rules.archive_limit(), 1_000);
    assert_eq!(second.custom_headparts, ["meshes/head.nif"]);

    // The first read retains the earlier values untouched.
    assert!(first.selected.prefers_conversion());
    assert_eq!(first.archive_rules.extension, ".ba2");
}

#[test]
fn load_for_run_refuses_missing_malformed_or_unsupported_profile_ini() {
    let missing_app = scratch_dir("load-for-run-missing");
    let missing = Profiles::new(&missing_app).open("MissingProfile");
    assert!(matches!(
        missing.load_for_run(),
        Err(ProfileError::Unavailable { path }) if path == missing.profile_ini()
    ));

    let malformed_app = copy_of_shipped("load-for-run-malformed");
    let malformed = Profiles::new(&malformed_app).open("SSE");
    let mut bytes = common::read(&malformed.profile_ini());
    bytes.extend_from_slice(b"not a key value line\r\n");
    std::fs::write(malformed.profile_ini(), &bytes).unwrap();
    assert!(matches!(
        malformed.load_for_run(),
        Err(ProfileError::Malformed { path, .. }) if path == malformed.profile_ini()
    ));

    let bad_game_app = copy_of_shipped("load-for-run-bad-game");
    let bad_game = Profiles::new(&bad_game_app).open("SSE");
    edit_profile_ini(&bad_game, "bsaGame", "7");
    assert!(matches!(
        bad_game.load_for_run(),
        Err(ProfileError::UnsupportedValue { key, value, .. })
            if key == "BSA/bsaGame" && value.as_deref() == Some("7")
    ));

    let bad_value_app = copy_of_shipped("load-for-run-bad-value");
    let bad_value = Profiles::new(&bad_value_app).open("SSE");
    edit_profile_ini(&bad_value, "meshesUser", "13");
    assert!(matches!(
        bad_value.load_for_run(),
        Err(ProfileError::UnsupportedValue { key, .. }) if key == "Meshes/meshesUser"
    ));
}

#[test]
fn load_for_run_refuses_an_unreadable_auxiliary_list_without_falling_back() {
    for name in [
        "ignoredMods.txt",
        "FilesToNotPack.txt",
        "customHeadparts.txt",
    ] {
        let app = copy_of_shipped(&format!("load-for-run-unreadable-{name}"));
        let fo4 = Profiles::new(&app).open("FO4");
        // A directory at the auxiliary path stops SSE fallback and fails to read.
        std::fs::create_dir(fo4.directory().join(name)).unwrap();

        let error = fo4
            .load_for_run()
            .expect_err("an unreadable auxiliary list must fail load_for_run");

        assert!(
            matches!(
                &error,
                ProfileError::AuxiliaryList { path, .. } if path == &fo4.directory().join(name)
            ),
            "{name}: {error:?}"
        );
        assert!(error.to_string().contains(name), "{name}: {error}");
    }
}

#[test]
fn load_for_run_reads_profile_ini_then_auxiliary_lists_in_order() {
    let app = copy_of_shipped("load-for-run-read-order");
    let fo4 = Profiles::new(&app).open("FO4");
    for name in [
        "ignoredMods.txt",
        "FilesToNotPack.txt",
        "customHeadparts.txt",
    ] {
        std::fs::create_dir(fo4.directory().join(name)).unwrap();
    }
    let original_ini = common::read(&fo4.profile_ini());
    edit_profile_ini(&fo4, "bsaGame", "99");

    // 1. `profile.ini` is read first.
    assert!(matches!(
        fo4.load_for_run(),
        Err(ProfileError::UnsupportedValue { key, value, .. })
            if key == "BSA/bsaGame" && value.as_deref() == Some("99")
    ));

    // Restore `profile.ini`: 2. `ignoredMods.txt` is read next.
    std::fs::write(fo4.profile_ini(), &original_ini).unwrap();
    assert!(matches!(
        fo4.load_for_run(),
        Err(ProfileError::AuxiliaryList { path, .. }) if path.ends_with("FO4/ignoredMods.txt")
    ));

    // Fix `ignoredMods.txt`: 3. `FilesToNotPack.txt` is read next.
    std::fs::remove_dir(fo4.directory().join("ignoredMods.txt")).unwrap();
    assert!(matches!(
        fo4.load_for_run(),
        Err(ProfileError::AuxiliaryList { path, .. }) if path.ends_with("FO4/FilesToNotPack.txt")
    ));

    // Fix `FilesToNotPack.txt`: 4. `customHeadparts.txt` is read last.
    std::fs::remove_dir(fo4.directory().join("FilesToNotPack.txt")).unwrap();
    assert!(matches!(
        fo4.load_for_run(),
        Err(ProfileError::AuxiliaryList { path, .. }) if path.ends_with("FO4/customHeadparts.txt")
    ));
}
