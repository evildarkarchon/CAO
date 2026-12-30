//! White-box seam tests for [`ArchiveFileReader`], [`ArchiveFileWriter`], and
//! [`VolumeProbes`] driven through `cao-core`'s [`ArchiveRunRequest`] seam.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cao_archive::{ArchiveFormat, Fo4Container, ReadArchive, write_archive};
use cao_archive_rules::{ArchiveData, ArchiveRules, ArchiveType, Game};
use cao_core::Error;
use cao_core::execution::MutationState;
use cao_core::routing::RequestedWork;
use cao_core::run::{
    ArchiveExtractionFailure, ArchiveExtractionResult, ArchiveFinalizationChoices,
    ArchiveFinalizationFailure, ArchiveFinalizationMutationKind, ArchiveFinalizationResult,
    ArchiveReader, ArchiveSeams, ArchiveWriter, CancellationToken, OptimizationRunResult,
    RunOutcome, RunPhase, RunPhaseStatus, SourceCleanup, SourceFilePin, VolumeProbe,
};
use cao_core::test_support::{ArchiveRunRequest, RecordingSink, SeamsBuilder};
use cao_winfs::{Access, Open, Share};
use directxtex::DXGI_FORMAT_R8G8B8A8_UNORM;

use super::{ArchiveFileReader, ArchiveFileWriter, VolumeProbes};
use crate::test_support::{scratch_dir, write, write_dds};

/// The game path every single-entry fixture Archive holds, as plans spell it.
const FIXTURE: &str = "textures/fixture.dds";

/// Builds each run's Archive seams over the production reader, the production
/// writer and the real volume probes, as production wires a run.
fn production_seams() -> SeamsBuilder {
    production_seams_with_probe(Arc::new(VolumeProbes))
}

/// Builds each run's Archive seams over the production reader and writer, with
/// `volume_probe` answering capacity and volume identity.
///
/// The reader and writer are made afresh for each run, as Preparing makes
/// them; `volume_probe` is shared by every run, so a scenario can keep a
/// clone to count or script its answers.
fn production_seams_with_probe(volume_probe: Arc<dyn VolumeProbe>) -> SeamsBuilder {
    Box::new(move || ArchiveSeams {
        reader: Arc::new(ArchiveFileReader::default()),
        volume_probe: Arc::clone(&volume_probe),
        writer: Arc::new(ArchiveFileWriter),
    })
}

/// The run's one Archive extraction attempt.
///
/// # Panics
///
/// When the run made no attempt or several, such as when its preflight
/// failed.
fn only_attempt(result: &OptimizationRunResult) -> &ArchiveExtractionResult {
    let attempts = result.archive_extraction_attempts();
    assert_eq!(attempts.len(), 1, "{:?}", result.failures());
    &attempts[0]
}

/// The lowercase, backslash-separated names stored in the real Archive at
/// `archive`, which must open as a known format.
fn archived_names(archive: &Path) -> Vec<String> {
    open(archive)
        .archived_assets()
        .unwrap()
        .into_iter()
        .map(|asset| asset.name.to_lowercase().replace('/', "\\"))
        .collect()
}

/// Writes an Archive of `game`'s `archive_type` at `out` holding `files`,
/// each a game path with its bytes, packed from a scratch folder beside
/// `out`'s directory, as Archive creation packs a Mod Root.
fn write_test_archive(
    out: &Path,
    game: Game,
    archive_type: ArchiveType,
    compress: bool,
    files: &[(&str, Vec<u8>)],
) {
    let input = out
        .parent()
        .unwrap()
        .with_file_name(format!("input-{}", out.file_name().unwrap().display()));
    // A missing folder is the expected case.
    let _ = std::fs::remove_dir_all(&input);
    let mut data = ArchiveData::new(&ArchiveRules::get(game), archive_type);
    for (game_path, bytes) in files {
        write(&input, game_path, bytes);
        assert!(data.add_file(input.join(game_path), bytes.len() as u64));
    }
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    write_archive(compress, &data, &input, out).unwrap();
}

/// A canonical Mod Root `mod` under a fresh scratch folder.
fn extraction_mod_root(name: &str) -> PathBuf {
    let root = scratch_dir(name).join("mod");
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Runs one Apply run over `root` that requests only Archive extraction,
/// with `cleanup` for each extracted source, over the production reader, the
/// SSE packer and the real volume probes. `after_preflight` runs on the
/// run's first Archive extraction phase record: after preflight planned
/// every Archive, before the first attempt.
fn extract(
    root: &Path,
    cleanup: SourceCleanup,
    after_preflight: impl Fn() + 'static,
) -> OptimizationRunResult {
    let archive_run = ArchiveRunRequest::new(root)
        .with_work([RequestedWork::ArchiveExtraction])
        .with_archive_extraction(cleanup);
    let configuration = archive_run.seams_configuration(production_seams());
    let sink = RecordingSink::on_first_record_of(RunPhase::ExtractingArchives, after_preflight);
    archive_run.execute(&configuration, Some(&sink), &CancellationToken::new())
}

/// A volume probe answering the same free space for every Mod Root, and each
/// root's real volume identity.
struct Capacity(Option<u64>);

impl VolumeProbe for Capacity {
    fn available_bytes(&self, _: &Path) -> Option<u64> {
        self.0
    }

    fn volume_identity(&self, root: &Path) -> Option<String> {
        VolumeProbes.volume_identity(root)
    }
}

/// A fresh, canonical Mod Root named `name` for one Archive Finalization test.
fn finalization_mod_root(scenario: &str, name: &str) -> PathBuf {
    let root = scratch_dir(&format!("finalization-{scenario}")).join(name);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Runs one Apply run over `root` that requests only Archive creation, with
/// `game`'s real rules and its Archive extension, and returns its recorded
/// Archive Finalization result. Safety Cleanup must find nothing left.
fn finalize(
    game: Game,
    root: &Path,
    choices: ArchiveFinalizationChoices,
    capacity: Option<u64>,
) -> ArchiveFinalizationResult {
    finalize_probing(game, root, choices, Arc::new(Capacity(capacity)))
}

/// [`finalize`] with any volume probe, which the run's Toolset shares.
fn finalize_probing(
    game: Game,
    root: &Path,
    choices: ArchiveFinalizationChoices,
    capacity: Arc<dyn VolumeProbe>,
) -> ArchiveFinalizationResult {
    let rules = ArchiveRules::get(game);
    let archive_run = ArchiveRunRequest::new(root)
        .with_archive_extension(rules.extension)
        .with_archive_finalization(choices);
    let configuration = archive_run
        .seams_configuration(production_seams_with_probe(capacity))
        .with_archive_rules(rules);

    let result = archive_run.execute(&configuration, None, &CancellationToken::new());

    assert!(
        result.cleanup_failures().is_empty(),
        "{:?}",
        result.cleanup_failures()
    );
    result
        .archive_finalization()
        .unwrap_or_else(|| panic!("no Archive Finalization: {:?}", result.failures()))
        .clone()
}

/// The canonical Dummy Plugin of `game`.
fn dummy(game: Game) -> Vec<u8> {
    ArchiveRules::get(game).dummy_plugin.to_vec()
}

/// The size of the file at `path`.
fn size(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

/// Opens a real Archive this phase wrote.
fn open(archive: &Path) -> ReadArchive {
    ReadArchive::open(archive)
        .unwrap()
        .expect("a known Archive format")
}

/// Sets `path`'s modification time a day back and returns it.
fn age(path: &Path) -> SystemTime {
    let earlier = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(earlier)
        .unwrap();
    std::fs::metadata(path).unwrap().modified().unwrap()
}

/// An Apply run whose Toolset is built over the production reader, the
/// production writer and the real volume probes packs a Loose Asset into an
/// SSE Archive that loads, and publishes its Dummy Plugin.
#[test]
fn a_run_over_the_production_adapters_packs_a_loose_asset_into_a_loadable_archive() {
    let root = scratch_dir("archive-run-seams").join("mod");
    write(&root, "meshes/asset.nif", b"mesh bytes");
    let archive_run = ArchiveRunRequest::new(&root);
    let configuration = archive_run.seams_configuration(production_seams());

    // `execute` also asserts the run made its one Safety Cleanup pass.
    let result = archive_run.execute(&configuration, None, &CancellationToken::new());

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    assert_eq!(
        result
            .phase(RunPhase::ArchiveFinalization)
            .map(|record| record.status()),
        Some(RunPhaseStatus::Executed)
    );
    let finalization = result.archive_finalization().unwrap();
    assert_eq!(finalization.attempts.len(), 1, "{:?}", finalization.failure);
    let attempt = &finalization.attempts[0];
    assert!(attempt.succeeded(), "{:?}", attempt.outcome);
    assert_eq!(attempt.archive_path, root.join("mod.bsa"));
    assert_eq!(archived_names(&attempt.archive_path), [r"meshes\asset.nif"]);
    assert!(!root.join("meshes/asset.nif").exists());
    assert_eq!(
        std::fs::read(root.join("mod.esp")).unwrap(),
        ArchiveRules::get(Game::Sse).dummy_plugin
    );
}

/// One row of the source-cleanup verification matrix.
#[derive(Debug, Clone, Copy)]
struct CleanupRow {
    name: &'static str,
    valid_archive: bool,
    delete_backup: bool,
    block_source_cleanup: bool,
    linked_backup: bool,
}

/// The source is backed up or removed only after a successful merge; an
/// existing backup, even a dangling link at a backup name, is never replaced;
/// and a cleanup blocked by another handle keeps the committed entries and,
/// since the source is still the same readable Archive, stays safe to
/// continue.
///
/// A run's preflight refuses an Archive it cannot read, so the failed rows
/// corrupt the source after preflight.
#[test]
fn source_cleanup_requires_a_successful_merge() {
    let row =
        |name, valid_archive, delete_backup, block_source_cleanup, linked_backup| CleanupRow {
            name,
            valid_archive,
            delete_backup,
            block_source_cleanup,
            linked_backup,
        };
    let rows = [
        row("failed-backup", false, false, false, false),
        row("failed-delete", false, true, false, false),
        row("successful-backup", true, false, false, false),
        row("successful-delete", true, true, false, false),
        row("dangling-backup", true, false, false, true),
        row("blocked-backup", true, false, true, false),
        row("blocked-delete", true, true, true, false),
    ];
    for row in rows {
        source_cleanup_row(row);
    }
}

fn source_cleanup_row(row: CleanupRow) {
    let name = row.name;
    let root = extraction_mod_root(&format!("cleanup-{name}"));
    let source = root.join("assets.bsa");
    let backup = root.join("assets.bsa.bak");
    std::fs::write(&backup, b"existing backup bytes").unwrap();
    let occupied = root.join("assets.bsa.bak.bak");
    if row.linked_backup
        && std::os::windows::fs::symlink_file(root.join("absent"), &occupied).is_err()
    {
        eprintln!("{name}: not run, the process cannot create symlinks");
        return;
    }
    write_test_archive(
        &source,
        Game::Sse,
        ArchiveType::Textures,
        false,
        &[(FIXTURE, b"archived bytes".to_vec())],
    );
    const CORRUPT: &[u8] = b"corrupt archive bytes";
    let original = if row.valid_archive {
        std::fs::read(&source).unwrap()
    } else {
        CORRUPT.to_vec()
    };
    // Permits extraction's reads while denying rename and delete, so the
    // failure comes after the merge.
    let lock = row
        .block_source_cleanup
        .then(|| Open::new(Access::READ, Share::READ).open(&source).unwrap());
    let cleanup = if row.delete_backup {
        SourceCleanup::Remove
    } else {
        SourceCleanup::Backup
    };
    let (corrupted, valid) = (source.clone(), row.valid_archive);

    let run = extract(&root, cleanup, move || {
        if !valid {
            std::fs::write(&corrupted, CORRUPT).unwrap();
        }
    });
    drop(lock);
    let result = only_attempt(&run);

    let extracted = row.valid_archive;
    let cleaned = extracted && !row.block_source_cleanup;
    assert_eq!(result.succeeded(), cleaned, "{name}: {:?}", result.outcome);
    assert_eq!(source.exists(), !cleaned, "{name}");
    assert_eq!(root.join(FIXTURE).exists(), extracted, "{name}");
    if row.block_source_cleanup {
        assert_eq!(
            result.outcome.failure_category(),
            Some(ArchiveExtractionFailure::SourceCleanupFailed),
            "{name}"
        );
        assert_eq!(
            result.outcome.mutation(),
            MutationState::Committed,
            "{name}"
        );
        assert!(result.safe_to_continue(), "{name}");
    }
    assert_eq!(std::fs::read(&backup).unwrap(), b"existing backup bytes");
    if !row.valid_archive || !row.delete_backup || row.block_source_cleanup {
        let retained = if cleaned {
            root.join(if row.linked_backup {
                "assets.bsa.bak.bak.bak"
            } else {
                "assets.bsa.bak.bak"
            })
        } else {
            source.clone()
        };
        assert_eq!(std::fs::read(&retained).unwrap(), original, "{name}");
    }
    if row.linked_backup {
        assert_eq!(std::fs::read_link(&occupied).unwrap(), root.join("absent"));
    }
    assert!(run.cleanup_failures().is_empty(), "{name}");
}

/// A source that is a link is refused by the pin before anything is read, so
/// neither the link nor its target is cleaned and nothing is extracted.
///
/// Discovery already excludes a linked entry, so the run's source becomes a
/// link only after preflight planned it: the Archive moves to a name no
/// discovery would take for an Archive, and a link to it takes its place.
#[test]
fn a_linked_source_is_not_extracted_or_cleaned() {
    for cleanup in [SourceCleanup::Backup, SourceCleanup::Remove] {
        let root = extraction_mod_root(&format!("linked-source-{cleanup:?}"));
        let target = root.join("original.dat");
        let source = root.join("assets.bsa");
        let probe = root.join("symlink-probe");
        if std::os::windows::fs::symlink_file(&target, &probe).is_err() {
            eprintln!("not run: the process cannot create symlinks");
            return;
        }
        std::fs::remove_file(&probe).unwrap();
        write_test_archive(
            &source,
            Game::Sse,
            ArchiveType::Textures,
            false,
            &[(FIXTURE, b"archived bytes".to_vec())],
        );
        let (planned, moved) = (source.clone(), target.clone());

        let run = extract(&root, cleanup, move || {
            std::fs::rename(&planned, &moved).unwrap();
            std::os::windows::fs::symlink_file(&moved, &planned).unwrap();
        });

        let result = only_attempt(&run);
        assert!(!result.succeeded());
        assert!(source.symlink_metadata().unwrap().is_symlink());
        assert!(target.exists());
        assert!(!root.join(FIXTURE).exists());
        assert!(run.cleanup_failures().is_empty());
    }
}

/// Once an extracted source is moved away and a new Archive put at its name,
/// neither cleanup nor the recovery pin touches the replacement or the
/// displaced original, and the extracted entry stays.
#[test]
fn a_replaced_source_is_not_cleaned() {
    for cleanup in [SourceCleanup::Backup, SourceCleanup::Remove] {
        let root = extraction_mod_root(&format!("replaced-source-{cleanup:?}"));
        let source = root.join("assets.bsa");
        let displaced = root.join("earlier.bsa");
        write_test_archive(
            &source,
            Game::Sse,
            ArchiveType::Textures,
            false,
            &[(FIXTURE, b"archived bytes".to_vec())],
        );
        let mut pin = SourceFilePin::new(&source, &root).unwrap();
        // The extracted entry, as extraction would have published it. No run
        // can replace a source its extraction pinned, so this scenario drives
        // `SourceFilePin` directly.
        write(&root, FIXTURE, b"archived bytes");

        pin.release_for_cleanup();
        std::fs::rename(&source, &displaced).unwrap();
        write_test_archive(
            &source,
            Game::Sse,
            ArchiveType::Textures,
            false,
            &[(FIXTURE, b"replacement bytes".to_vec())],
        );

        let cleaned = match cleanup {
            SourceCleanup::Remove => pin.remove_if_unchanged(),
            SourceCleanup::Backup => pin.backup_if_unchanged().map(|_| ()),
        };
        assert!(cleaned.is_err());
        assert!(pin.pin_unchanged_for_recovery().is_err());
        drop(pin);
        assert!(source.exists());
        assert!(displaced.exists());
        assert!(!root.join("assets.bsa.bak").exists());
        assert_eq!(
            std::fs::read(root.join(FIXTURE)).unwrap(),
            b"archived bytes"
        );
    }
}

/// The reader keeps an Archive mapped between entries, and that mapping stops
/// source cleanup's identity-bound delete (Win32 delete disposition). Once
/// released, the source can be deleted, or renamed to its backup, straight
/// after extraction.
#[test]
fn a_released_source_can_be_deleted_and_renamed_straight_after_extraction() {
    let root = extraction_mod_root("released-source");
    for cleanup in [SourceCleanup::Remove, SourceCleanup::Backup] {
        let source = root.join(format!("{cleanup:?}.bsa"));
        write_test_archive(
            &source,
            Game::Sse,
            ArchiveType::Textures,
            true,
            &[(FIXTURE, b"archived bytes".repeat(100))],
        );
        let reader = ArchiveFileReader::default();
        let listed = reader.list_entries(&source).unwrap();
        assert_eq!(listed.len(), 1);
        let mut pin = SourceFilePin::new(&source, &root).unwrap();
        let mut out = Vec::new();
        reader
            .extract_entry(&source, &listed[0].name, &mut out)
            .unwrap();
        assert_eq!(out, b"archived bytes".repeat(100));
        if cleanup == SourceCleanup::Remove {
            assert!(
                pin.remove_if_unchanged().is_err(),
                "a mapped Archive cannot be deleted, so the reader must be released first"
            );
            assert!(source.exists());
        }

        reader.release();
        match cleanup {
            SourceCleanup::Remove => pin.remove_if_unchanged().unwrap(),
            SourceCleanup::Backup => {
                let backup = pin.backup_if_unchanged().unwrap();
                assert_eq!(backup, root.join("Backup.bsa.bak"));
                drop(pin);
                // Nothing holds the renamed source either.
                std::fs::remove_file(&backup).unwrap();
            }
        }
        assert!(!source.exists());
    }
}

/// The capacity estimate a shortage reports is never less than the Archive
/// and Dummy Plugin really published, for each supported game.
#[test]
fn the_capacity_estimate_covers_the_published_archive_and_plugin() {
    for (game, archive) in [
        (Game::Tes5, "mod.bsa"),
        (Game::Sse, "mod.bsa"),
        (Game::Fo4, "mod - Main.ba2"),
    ] {
        let root = finalization_mod_root(&format!("estimate-{game:?}"), "mod");
        write(&root, "meshes/asset.nif", &[b'x'; 8192]);
        let choices = ArchiveFinalizationChoices::default();

        let rejected = finalize(game, &root, choices, Some(0));
        let estimate = rejected.attempts[0]
            .outcome
            .failure()
            .and_then(|failure| failure.capacity_shortage())
            .expect("no space is a capacity shortage")
            .required;

        let result = finalize(game, &root, choices, None);
        assert_eq!(result.attempts.len(), 1);
        let attempt = &result.attempts[0];
        assert!(attempt.succeeded(), "{game:?}: {:?}", attempt.outcome);
        assert_eq!(attempt.archive_path, root.join(archive));
        let published = size(&attempt.archive_path) + size(&root.join("mod.esp"));
        assert!(estimate >= published, "{game:?}: {estimate} < {published}");
    }
}

/// An existing Archive gets the selected game's canonical Dummy Plugin at its
/// suffix-free name.
#[test]
fn existing_archive_plugin_names_follow_the_profile() {
    for (game, archive) in [
        (Game::Tes5, "bundle.bsa"),
        (Game::Sse, "bundle - Textures.bsa"),
        (Game::Fo4, "bundle - Main.ba2"),
        (Game::Fo4, "bundle - Textures.ba2"),
    ] {
        let root = finalization_mod_root(&format!("existing-names-{archive}"), "mod");
        write(&root, archive, b"retained archive");

        let result = finalize(game, &root, ArchiveFinalizationChoices::default(), None);

        assert!(result.attempts.is_empty());
        assert_eq!(result.failure, None, "{archive}");
        assert_eq!(result.mutations.len(), 1, "{archive}");
        let plugin = root.join("bundle.esp");
        let mutation = &result.mutations[0];
        assert_eq!(mutation.mod_root, root);
        assert_eq!(mutation.path, plugin);
        assert_eq!(
            mutation.kind,
            ArchiveFinalizationMutationKind::PluginCreation
        );
        assert_eq!(mutation.mutation, MutationState::Committed);
        assert_eq!(std::fs::read(&plugin).unwrap(), dummy(game), "{archive}");
        // Only the durable ownership controls stay; Safety Cleanup removed
        // the run's staging child.
        for entry in std::fs::read_dir(root.join(".cao-staging")).unwrap() {
            assert!(!entry.unwrap().file_type().unwrap().is_dir());
        }
    }
}

/// FO4's Main and Textures Archives share one Loading Plugin: it is created
/// once, and an existing full plugin or exact dummy is kept as it is.
#[test]
fn existing_fo4_archives_share_one_loading_plugin() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PreexistingPlugin {
        None,
        FullPlugin,
        ExactDummy,
    }

    for preexisting in [
        PreexistingPlugin::None,
        PreexistingPlugin::FullPlugin,
        PreexistingPlugin::ExactDummy,
    ] {
        let root = finalization_mod_root(&format!("shared-plugin-{preexisting:?}"), "mod");
        write(&root, "bundle - Main.ba2", b"retained main archive");
        write(&root, "bundle - Textures.ba2", b"retained texture archive");
        let dummy_path = root.join("bundle.esp");
        let full = root.join("bundle.esm");
        let (original, bytes) = match preexisting {
            PreexistingPlugin::FullPlugin => (full.clone(), b"full loading plugin".to_vec()),
            PreexistingPlugin::None | PreexistingPlugin::ExactDummy => {
                (dummy_path.clone(), dummy(Game::Fo4))
            }
        };
        if preexisting != PreexistingPlugin::None {
            std::fs::write(&original, &bytes).unwrap();
        }

        let result = finalize(
            Game::Fo4,
            &root,
            ArchiveFinalizationChoices::default(),
            None,
        );

        assert!(result.attempts.is_empty());
        assert_eq!(result.failure, None, "{preexisting:?}");
        assert!(result.safe_to_continue);
        if preexisting == PreexistingPlugin::None {
            assert_eq!(result.mutations.len(), 1);
            assert_eq!(result.mutations[0].path, dummy_path);
            assert_eq!(result.mutations[0].mutation, MutationState::Committed);
        } else {
            assert!(result.mutations.is_empty(), "{preexisting:?}");
        }
        assert_eq!(std::fs::read(&original).unwrap(), bytes, "{preexisting:?}");
        if preexisting == PreexistingPlugin::FullPlugin {
            assert!(!dummy_path.exists());
        }
    }
}

/// Output names come from a same-size full plugin, never from an exact Dummy
/// Plugin, and that full plugin loads the output, so no dummy is published.
#[test]
fn output_names_come_from_full_plugins_not_exact_dummies() {
    for (game, archive) in [
        (Game::Tes5, "loader.bsa"),
        (Game::Sse, "loader - Textures.bsa"),
        (Game::Fo4, "loader - Textures.ba2"),
    ] {
        let root = finalization_mod_root(&format!("exact-dummy-names-{game:?}"), "mod");
        // An FO4 Textures BA2 parses its DDS sources, so every game gets a
        // real Texture.
        write_dds(
            &root.join("textures/asset.dds"),
            DXGI_FORMAT_R8G8B8A8_UNORM,
            4,
        );
        write(&root, "dummy.esp", &dummy(game));
        write(&root, "loader.esm", &vec![0u8; dummy(game).len()]);
        let choices = ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        };

        let result = finalize(game, &root, choices, None);

        assert_eq!(result.attempts.len(), 1);
        let attempt = &result.attempts[0];
        assert!(attempt.succeeded(), "{game:?}: {:?}", attempt.outcome);
        assert_eq!(attempt.archive_path, root.join(archive));
        assert!(
            result
                .mutations
                .iter()
                .all(|mutation| mutation.kind != ArchiveFinalizationMutationKind::PluginCreation)
        );
        assert!(!root.join("loader.esp").exists());
    }
}

/// A plugin that appears after planning at another recognized name loads the
/// output, so no Dummy Plugin is published and the plugin is left untouched.
#[test]
fn a_plugin_appearing_at_another_recognized_name_is_reused() {
    for (game, plugin_name) in [
        (Game::Tes5, "mod.esm"),
        (Game::Sse, "mod - Textures.esl"),
        (Game::Fo4, "mod.esm"),
    ] {
        let root = finalization_mod_root(&format!("recheck-names-{game:?}"), "mod");
        let source = if game == Game::Fo4 {
            "meshes/asset.nif"
        } else {
            "textures/asset.dds"
        };
        write(&root, source, b"source bytes");
        let alternate = root.join(plugin_name);
        let appeared: Arc<Mutex<Option<SystemTime>>> = Arc::default();
        // The run's Toolset shares the probe, so it owns what it touches.
        struct Appearing {
            plugin: PathBuf,
            appeared: Arc<Mutex<Option<SystemTime>>>,
        }
        impl VolumeProbe for Appearing {
            fn available_bytes(&self, _: &Path) -> Option<u64> {
                // Planning found no Loading Plugin; one appears now.
                let mut appeared = self.appeared.lock().unwrap();
                if appeared.is_none() {
                    std::fs::write(&self.plugin, b"existing loading plugin").unwrap();
                    *appeared = Some(age(&self.plugin));
                }
                None
            }

            fn volume_identity(&self, root: &Path) -> Option<String> {
                VolumeProbes.volume_identity(root)
            }
        }
        let choices = ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        };

        let result = finalize_probing(
            game,
            &root,
            choices,
            Arc::new(Appearing {
                plugin: alternate.clone(),
                appeared: Arc::clone(&appeared),
            }),
        );

        let original = appeared.lock().unwrap().expect("the plugin appeared");
        assert_eq!(result.attempts.len(), 1);
        let attempt = &result.attempts[0];
        assert!(attempt.succeeded(), "{game:?}: {:?}", attempt.outcome);
        assert_eq!(attempt.outcome.mutation(), MutationState::Committed);
        assert!(
            result
                .mutations
                .iter()
                .all(|mutation| mutation.kind != ArchiveFinalizationMutationKind::PluginCreation)
        );
        assert!(open(&attempt.archive_path).archived_assets().is_ok());
        assert!(!root.join(source).exists());
        // The planned fallback name stays free.
        assert!(!root.join("mod.esp").exists());
        assert_eq!(
            std::fs::metadata(&alternate).unwrap().modified().unwrap(),
            original
        );
    }
}

/// With FO4's Archive Rules, Textures always go into their own compressed DX10
/// Textures BA2, even when merging is requested and compression is off; the
/// Main BA2 holds only the other files, uncompressed.
#[test]
fn fo4_textures_always_get_a_compressed_dx10_ba2() {
    let root = finalization_mod_root("fo4-textures-dx10", "mod");
    write_dds(
        &root.join("textures/asset.dds"),
        DXGI_FORMAT_R8G8B8A8_UNORM,
        64,
    );
    write(&root, "meshes/asset.nif", &b"NiTriShape ".repeat(200));
    let choices = ArchiveFinalizationChoices {
        compress: false,
        merge_textures: true,
        ..ArchiveFinalizationChoices::default()
    };

    let result = finalize(Game::Fo4, &root, choices, None);

    assert_eq!(result.attempts.len(), 2);
    assert!(result.attempts.iter().all(|attempt| attempt.succeeded()));
    let main = open(&root.join("mod - Main.ba2"));
    assert_eq!(main.header().format, ArchiveFormat::Fo4);
    assert_eq!(main.header().container, Some(Fo4Container::General));
    let main_assets = main.archived_assets().unwrap();
    assert_eq!(main_assets.len(), 1);
    assert!(main_assets[0].name.to_lowercase().ends_with(".nif"));
    assert!(!main_assets[0].compressed);
    let textures = open(&root.join("mod - Textures.ba2"));
    assert_eq!(textures.header().container, Some(Fo4Container::Dx10));
    let texture_assets = textures.archived_assets().unwrap();
    assert_eq!(texture_assets.len(), 1);
    assert!(texture_assets[0].compressed);
    assert_eq!(
        std::fs::read(root.join("mod.esp")).unwrap(),
        dummy(Game::Fo4)
    );
}

/// Quarantined files are never packed: `.caobad` and `.caobad.N` match no
/// game's classification rule, so they stay loose beside the new Archive and
/// are never deleted as packed sources.
#[test]
fn quarantined_files_are_never_packed() {
    for game in [Game::Tes5, Game::Sse, Game::Fo4] {
        let root = finalization_mod_root(&format!("quarantine-{game:?}"), "mod");
        write(&root, "meshes/good.nif", b"packed mesh bytes");
        write(&root, "meshes/broken.nif.caobad", b"quarantined mesh bytes");
        write(
            &root,
            "textures/broken.dds.caobad.1",
            b"quarantined texture bytes",
        );

        let result = finalize(game, &root, ArchiveFinalizationChoices::default(), None);

        assert_eq!(result.attempts.len(), 1, "{game:?}");
        let attempt = &result.attempts[0];
        assert!(attempt.succeeded(), "{game:?}: {:?}", attempt.outcome);
        assert_eq!(
            archived_names(&attempt.archive_path),
            [r"meshes\good.nif"],
            "{game:?}"
        );
        assert!(!root.join("meshes/good.nif").exists());
        assert!(root.join("meshes/broken.nif.caobad").exists());
        assert!(root.join("textures/broken.dds.caobad.1").exists());
    }
}

/// `ArchiveFileWriter` forwards the logical planned `archive_path` to
/// `cao-archive`, so write errors name the planned output Archive rather than
/// an internal `.cao-staging` file.
#[test]
fn archive_file_writer_errors_name_the_logical_planned_archive_path() {
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("simulated disk full"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    for (game, archive_name) in [(Game::Sse, "mod.bsa"), (Game::Fo4, "mod - Main.ba2")] {
        let root = finalization_mod_root(&format!("writer-error-path-{game:?}"), "mod");
        let source = root.join("meshes/asset.nif");
        write(&root, "meshes/asset.nif", b"mesh payload");
        let mut data = ArchiveData::new(&ArchiveRules::get(game), ArchiveType::Standard);
        assert!(data.add_file(source, 12));
        let planned = root.join(archive_name);

        let error = ArchiveFileWriter
            .write(&data, false, &root, &planned, &mut FailingWriter, &|| false)
            .unwrap_err();
        let Error::Archive(detail) = error else {
            panic!("expected Error::Archive, got {error:?}");
        };
        assert!(
            detail.contains(&planned.display().to_string()),
            "{game:?}: expected logical path `{}` in `{detail}`",
            planned.display()
        );
        assert!(
            !detail.contains(".cao-staging"),
            "{game:?}: staging path leaked into `{detail}`"
        );
    }
}

/// End-to-end through `RunExecutor`: when `ArchiveFileWriter` fails during
/// Archive Finalization (here exceeding a BSA size cap after a source grows
/// between planning and writing), the recorded `WriteFailed` detail names the
/// planned output Archive path rather than `.cao-staging`, and Safety Cleanup
/// removes the staged file cleanly.
#[test]
fn a_finalization_write_failure_names_the_logical_planned_archive_path_not_staging() {
    let root = finalization_mod_root("writer-error-logical-run", "mod");
    let source = root.join("meshes/asset.nif");
    write(&root, "meshes/asset.nif", &[b'a'; 100]);

    struct GrowSourceBeforeWrite {
        source: PathBuf,
        calls: AtomicUsize,
    }

    impl VolumeProbe for GrowSourceBeforeWrite {
        fn available_bytes(&self, _: &Path) -> Option<u64> {
            // Call 1 is planning's capacity check; call 2 is the attempt's
            // recheck, just before pinning and writing.
            if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
                std::fs::write(&self.source, vec![b'b'; 1024]).unwrap();
            }
            None
        }

        fn volume_identity(&self, root: &Path) -> Option<String> {
            VolumeProbes.volume_identity(root)
        }
    }

    let rules = ArchiveRules::for_test(Game::Sse, 1024, Some(400));
    let archive_run = ArchiveRunRequest::new(&root)
        .with_archive_extension(rules.extension)
        .with_archive_finalization(ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        });
    let configuration = archive_run
        .seams_configuration(production_seams_with_probe(Arc::new(
            GrowSourceBeforeWrite {
                source: source.clone(),
                calls: AtomicUsize::new(0),
            },
        )))
        .with_archive_rules(rules);

    let result = archive_run.execute(&configuration, None, &CancellationToken::new());

    assert!(
        result.cleanup_failures().is_empty(),
        "{:?}",
        result.cleanup_failures()
    );
    let finalization = result.archive_finalization().unwrap();
    assert_eq!(finalization.attempts.len(), 1);
    let attempt = &finalization.attempts[0];
    assert_eq!(
        attempt.outcome.failure_category(),
        Some(ArchiveFinalizationFailure::WriteFailed)
    );
    let detail = attempt.outcome.failure().unwrap().detail();
    let expected_path = root.join("mod.bsa");
    assert!(
        detail.contains(&expected_path.display().to_string()),
        "expected planned path `{}` in `{detail}`",
        expected_path.display()
    );
    assert!(
        !detail.contains(".cao-staging"),
        "staging path leaked into `{detail}`"
    );
    assert!(!expected_path.exists());
    assert!(source.exists());
}
