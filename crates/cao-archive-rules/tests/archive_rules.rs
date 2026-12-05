//! Per-game Archive Rules tables and effective maximum sizes for shipped
//! profiles.

use cao_archive_rules::{ArchiveRules, ArchiveVersion, Game};

#[test]
fn tes5_uses_bsa_v104_with_no_suffixes() {
    let rules = ArchiveRules::get(Game::Tes5);
    assert_eq!(rules.game, Game::Tes5);
    assert_eq!(rules.format, ArchiveVersion::Tes5);
    // TES5 has no texture format, so Textures archives fall back to v104.
    assert_eq!(rules.texture_format, None);
    assert_eq!(rules.suffix, None);
    assert_eq!(rules.texture_suffix, None);
    assert_eq!(rules.extension, ".bsa");
    assert_eq!(rules.plugin_extensions, [".esm", ".esp"]);
    assert_eq!(rules.archive_limit(), 2_097_152_000);
}

#[test]
fn sse_uses_bsa_v105_with_a_textures_suffix() {
    let rules = ArchiveRules::get(Game::Sse);
    assert_eq!(rules.game, Game::Sse);
    assert_eq!(rules.format, ArchiveVersion::Sse);
    assert_eq!(rules.texture_format, Some(ArchiveVersion::Sse));
    assert_eq!(rules.suffix, None);
    assert_eq!(rules.texture_suffix, Some("Textures"));
    assert_eq!(rules.extension, ".bsa");
    assert_eq!(rules.plugin_extensions, [".esl", ".esm", ".esp"]);
    assert_eq!(rules.archive_limit(), 2_097_152_000);
}

#[test]
fn fo4_uses_gnrl_and_dx10_ba2s_with_main_and_textures_suffixes() {
    let rules = ArchiveRules::get(Game::Fo4);
    assert_eq!(rules.game, Game::Fo4);
    assert_eq!(rules.format, ArchiveVersion::Fo4);
    assert_eq!(rules.texture_format, Some(ArchiveVersion::Fo4Dx));
    assert_eq!(rules.suffix, Some("Main"));
    assert_eq!(rules.texture_suffix, Some("Textures"));
    assert_eq!(rules.extension, ".ba2");
    assert_eq!(rules.plugin_extensions, [".esl", ".esm", ".esp"]);
    assert_eq!(rules.archive_limit(), 4_194_304_000);
}

#[test]
fn a_profile_with_no_archive_limit_gets_its_games_default() {
    for (game, default) in [
        (Game::Tes5, 2_097_152_000),
        (Game::Sse, 2_097_152_000),
        (Game::Fo4, 4_194_304_000),
    ] {
        let rules = ArchiveRules::for_profile(game, None);
        assert_eq!(rules.archive_limit(), default, "{game:?}");
    }
}

#[test]
fn a_profile_may_ask_for_archives_smaller_than_its_games_default() {
    // 1 GiB is under SSE's 2000 MiB default, which is not a floor.
    let rules = ArchiveRules::for_profile(Game::Sse, Some(1_073_741_824));
    assert_eq!(rules.archive_limit(), 1_073_741_824);
    let rules = ArchiveRules::for_profile(Game::Fo4, Some(100));
    assert_eq!(rules.archive_limit(), 100);
}

#[test]
fn a_skyrim_profiles_archive_limit_stops_at_the_2_gib_size_cap() {
    // 2 GiB is the practical limit of a Skyrim BSA, so no Profile, copied or
    // not, packs one past it.
    for game in [Game::Tes5, Game::Sse] {
        assert_eq!(
            ArchiveRules::for_profile(game, None).size_cap(),
            Some(2_147_483_648),
            "{game:?}"
        );
        for (limit, expected) in [
            (2_147_483_647, 2_147_483_647),
            (2_147_483_648, 2_147_483_648),
            (2_147_483_649, 2_147_483_648),
            (8_589_934_592, 2_147_483_648),
            (u64::MAX, 2_147_483_648),
        ] {
            let rules = ArchiveRules::for_profile(game, Some(limit));
            assert_eq!(rules.archive_limit(), expected, "{limit} under {game:?}");
        }
    }
}

#[test]
fn a_fallout_4_profiles_archive_limit_is_never_capped() {
    // FO4's 4000 MiB is only the Creation Kit's limit; the BA2 itself and
    // the game take far larger Archives.
    assert_eq!(ArchiveRules::for_profile(Game::Fo4, None).size_cap(), None);
    for limit in [8_589_934_592, u64::MAX] {
        let rules = ArchiveRules::for_profile(Game::Fo4, Some(limit));
        assert_eq!(rules.archive_limit(), limit);
    }
}

#[test]
fn only_fallout_4_keeps_textures_in_their_own_archive() {
    // FO4 writes Textures as a DX10 BA2 beside its `GNRL` Main BA2; the
    // Skyrim games write both as the same BSA.
    assert!(!ArchiveRules::for_profile(Game::Tes5, None).keeps_textures_separate());
    assert!(!ArchiveRules::for_profile(Game::Sse, None).keeps_textures_separate());
    assert!(ArchiveRules::for_profile(Game::Fo4, None).keeps_textures_separate());
}

#[test]
fn shipped_profile_limits_give_the_effective_archive_limits() {
    // `maxBsaUncompressedSize` from `profiles/*/profile.ini`, as whole bytes.
    // The BSA Profiles' 1.96 GiB is under the 2 GiB cap, and FO4's 3.9 GiB is
    // taken as requested.
    for (game, limit, expected) in [
        (Game::Tes5, 2_104_533_975, 2_104_533_975),
        (Game::Sse, 2_104_533_975, 2_104_533_975),
        (Game::Fo4, 4_187_593_113, 4_187_593_113),
    ] {
        let rules = ArchiveRules::for_profile(game, Some(limit));
        assert_eq!(rules.archive_limit(), expected, "{game:?}");
    }
}
