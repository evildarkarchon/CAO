//! End-to-end Archive Finalization through the production wiring: whole
//! Apply runs packing Loose Assets into loadable Archives, keeping Packing
//! Exclusions loose, pruning emptied directories, and honouring per-run
//! Archive Finalization choices across runs on one service.

mod common;

use std::path::Path;

use cao_archive::ReadArchive;
use cao_archive_rules::{ArchiveRules, Game};
use cao_core::run::{ArchiveFinalizationMutationKind, MutationKind, RunOutcome};
use cao_optimizers::composition::run_service;
use common::{app_dir, canonical, profile_options, serial, start_and_wait, write};

/// The canonical Dummy Plugin of `game`.
fn dummy(game: Game) -> Vec<u8> {
    ArchiveRules::get(game).dummy_plugin.to_vec()
}

/// Opens a real Archive this phase wrote.
fn open(archive: &Path) -> ReadArchive {
    ReadArchive::open(archive)
        .unwrap()
        .expect("a known Archive format")
}

/// Through the production wiring: an SSE Apply run that requests
/// Archive creation packs the Loose Assets into new Archives with a Dummy
/// Plugin, keeps the profile's Packing Exclusions loose, deletes the packed
/// sources and prunes the emptied folders.
#[test]
fn an_sse_apply_packs_loose_assets_into_loadable_archives() {
    let _serial = serial();
    let app = app_dir("finalization-sse-apply");
    let root = canonical(&{
        let root = app.join("mods").join("Mod");
        std::fs::create_dir_all(&root).unwrap();
        root
    });
    write(
        &root,
        "meshes/armor/cuirass.nif",
        &b"NiTriShape ".repeat(300),
    );
    write(
        &root,
        "textures/armor/cuirass.dds",
        &b"texture bytes".repeat(50),
    );
    write(&root, "sound/fx/hit.wav", &b"RIFF wave ".repeat(30));
    // The shipped SSE `FilesToNotPack.txt` keeps behaviour files loose for
    // FNIS and Nemesis.
    let excluded = root.join("meshes/actors/character/behaviors/0_master.hkx");
    write(
        &root,
        "meshes/actors/character/behaviors/0_master.hkx",
        b"behavior",
    );

    let mut options = profile_options(&app, "SSE");
    options.dry_run = false;
    options.user_path = root.to_string_lossy().into_owned();
    options.textures_necessary = false;
    options.textures_compress = false;
    options.textures_mipmaps = false;
    options.textures_resize_ratio = false;
    options.textures_resize_size = false;
    options.meshes_optimization_level = 0;
    options.meshes_resave = false;
    options.animations_optimization = false;
    options.bsa_extract = false;
    options.bsa_create = true;
    // The options model's default; the shipped `settings.ini` lacks the key.
    options.bsa_merge_incompressible = true;
    let result = start_and_wait(&run_service(&app), "SSE", &options);

    assert_eq!(result.outcome(), RunOutcome::Succeeded, "{result:?}");
    let finalization = result.archive_finalization().unwrap();
    let archives: Vec<_> = finalization
        .attempts
        .iter()
        .map(|attempt| attempt.archive_path.clone())
        .collect();
    // SSE merges Incompressible files into the Standard Archive by default and
    // keeps Textures apart.
    assert_eq!(
        archives,
        [root.join("Mod.bsa"), root.join("Mod - Textures.bsa")]
    );
    let mut packed: Vec<_> = archives
        .iter()
        .flat_map(|archive| open(archive).archived_assets().unwrap())
        .map(|asset| asset.name.to_lowercase())
        .collect();
    packed.sort();
    assert_eq!(
        packed,
        [
            r"meshes\armor\cuirass.nif",
            r"sound\fx\hit.wav",
            r"textures\armor\cuirass.dds",
        ]
    );
    assert_eq!(
        std::fs::read(root.join("Mod.esp")).unwrap(),
        dummy(Game::Sse)
    );
    assert!(excluded.exists());
    for packed_dir in ["textures", "sound", "meshes/armor"] {
        assert!(
            !root.join(packed_dir).exists(),
            "{packed_dir} was not pruned"
        );
    }
    let pruned = finalization
        .mutations
        .iter()
        .find(|mutation| mutation.kind == ArchiveFinalizationMutationKind::EmptyDirectoryPruning)
        .unwrap();
    // textures/armor, textures, sound/fx, sound and meshes/armor.
    assert_eq!(pruned.count, 5);
    let summary = result
        .mutation_summaries()
        .iter()
        .find(|summary| summary.kind == MutationKind::ArchiveFinalization)
        .unwrap();
    // Two Archives, one Dummy Plugin and five pruned directories.
    assert_eq!(summary.committed, 2 + 1 + 5);
}

/// Spec (#618): one production service serves a session. Two Apply runs
/// started on it in turn, the first compressing and deleting the packed
/// sources and the second doing neither, each pack by their own Run
/// Request's Archive Finalization choices, not the choices of the run before.
#[test]
fn one_service_finalizes_each_run_with_its_own_archive_finalization_choices() {
    let _serial = serial();
    let app = app_dir("finalization-one-service");
    let service = run_service(&app);
    let roots = ["First", "Second"].map(|name| {
        let root = app.join("mods").join(name);
        std::fs::create_dir_all(&root).unwrap();
        let root = canonical(&root);
        // Repetitive bytes, so a compressed Archive really compresses them.
        write(&root, "meshes/thing.nif", &b"NiTriShape ".repeat(300));
        root
    });

    let mut options = profile_options(&app, "SSE");
    options.dry_run = false;
    options.textures_necessary = false;
    options.textures_compress = false;
    options.textures_mipmaps = false;
    options.textures_resize_ratio = false;
    options.textures_resize_size = false;
    options.meshes_optimization_level = 0;
    options.meshes_resave = false;
    options.animations_optimization = false;
    options.bsa_extract = false;
    options.bsa_create = true;

    options.user_path = roots[0].to_string_lossy().into_owned();
    options.bsa_compress = true;
    options.bsa_delete_source = true;
    let first = start_and_wait(&service, "SSE", &options);

    options.user_path = roots[1].to_string_lossy().into_owned();
    options.bsa_compress = false;
    options.bsa_delete_source = false;
    let second = start_and_wait(&service, "SSE", &options);

    for result in [&first, &second] {
        assert_eq!(result.outcome(), RunOutcome::Succeeded, "{result:?}");
    }
    let packed = |archive: &Path| {
        let assets = open(archive).archived_assets().unwrap();
        assert_eq!(assets.len(), 1, "{}", archive.display());
        (assets[0].name.to_lowercase(), assets[0].compressed)
    };
    // The first run compressed its Archive and deleted the packed source.
    assert_eq!(
        packed(&roots[0].join("First.bsa")),
        (r"meshes\thing.nif".to_owned(), true)
    );
    assert!(!roots[0].join("meshes/thing.nif").exists());
    // The second run neither compressed nor deleted.
    assert_eq!(
        packed(&roots[1].join("Second.bsa")),
        (r"meshes\thing.nif".to_owned(), false)
    );
    assert!(roots[1].join("meshes/thing.nif").exists());
}
