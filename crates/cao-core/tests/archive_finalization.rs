//! The Archive Finalization phase through whole Optimization Runs over
//! in-process [`ArchiveRules`](cao_archive_rules::ArchiveRules),
//! [`FakeArchiveWriter`](cao_core::test_support::FakeArchiveWriter), a fake
//! reader and volume probes, and real Mod Root directories.
//!
//! Using real in-process Archive Rules with a fake Archive writer pins the
//! phase's own logic: capacity, naming, Loading Plugins, publication, source
//! cleanup, cancellation and evidence.
//!
//! Every scenario is an Apply run over Mod Roots holding only Loose Assets
//! and existing Archives, and requests no Archive extraction, so the
//! preflight and extraction have nothing to do and never sample free space:
//! every volume probe call comes from Archive Finalization (#597). The
//! request asks for Archive creation, or only Texture work, and the Packing
//! Exclusions come from the run's Selected Profile, so Preparing makes the
//! phase's preparation as production does. A scenario acts mid-phase from a
//! fake the phase calls, such as the volume probe or the writer, and asserts
//! on the run's Run Evidence and the filesystem.
//!
//! Ported in `cao-optimizers` against real Archives, each naming its origin:
//! `finalizationCapacityEstimateCoversPublishedOutput`,
//! `existingArchivePluginNamesFollowProfile`,
//! `existingArchivesShareLoadingPlugin`, `plannedOutputNamesUseExactDummyBytes`
//! and `plannedOutputRechecksLoadingPluginNames`, whose rows are per-game rules.
//!
//! Not ported, with reasons:
//! - `volumeQueriesAcceptLongModRoots` and
//!   `volumeMountPointGrowsForLongMountedFolders`: native volume queries are
//!   `cao-winfs`'s, whose `volumes.rs` covers long paths and mount points.
//! - The SSE and FO4 rows of `finalizationRemovesOnlyExactDummyPlugins`: the
//!   canonical bytes are per game, so the fake game's single row stands for
//!   both; `cao-archive-rules` pins each game's Dummy Plugin bytes.
//! - The non-Windows branches of the linked Loading Plugin scenarios: the
//!   port is Windows only.
//! - `evidenceFailuresPropagateUnchanged`: every row ran the phase over Run
//!   Evidence no run leaves it in (the phase already left, or its result or
//!   output total already recorded). The evidence invariants it relied on are
//!   pinned in `cao-core`'s own `run/evidence/tests.rs` (#597).
//! - `finalizationRejectsChangedDummyPluginParent`: unreachable, because
//!   Apply Preparing pins every Mod Root for the whole run, so a run's Mod
//!   Root cannot be swapped for a junction (the rename fails with a sharing
//!   violation). The guard in Dummy Plugin removal stays as defense in depth
//!   (#595, #598).

mod common;

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::ffi::OsStringExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cao_archive_rules::{ArchiveData, ArchiveRules, ArchiveType, Game};
use cao_core::execution::MutationState;
use cao_core::routing::RequestedWork;
use cao_core::run::{
    ArchiveFinalizationChoices, ArchiveFinalizationFailure, ArchiveFinalizationMutationKind,
    ArchiveFinalizationResult, ArchiveReader, ArchiveSeams, ArchiveWriter, CancellationToken,
    MutationKind, MutationSummary, OptimizationRunResult, RunDiagnostic, RunDiagnosticCode,
    RunFailure, RunObservationSink, RunOutcome, RunPhase, RunPhaseRecord, RunProgress,
};
use cao_core::test_support::{
    ArchiveRunRequest, FakeArchiveReader, FakeArchiveWriter, FakeVolumeProbe, LockedStagedFile,
    Observed, RecordingSink, ScriptedToolset,
};
use cao_core::{Error, OperationFailure};
use common::{archives_in, canonical, junction, scratch_dir};

/// More bytes than any scenario needs.
const UNLIMITED: u64 = u64::MAX;

/// `FILE_SHARE_READ`, for handles that deny writing and deleting.
const SHARE_READ: u32 = 0x1;
/// `FILE_SHARE_WRITE | FILE_SHARE_DELETE`, for a handle that denies reading.
const SHARE_WRITE_DELETE: u32 = 0x2 | 0x4;

/// Writes `contents` to `path`, creating its parents.
fn write_file(path: &Path, contents: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// A fresh, canonical scratch directory for one scenario.
fn scratch(name: &str) -> PathBuf {
    canonical(&scratch_dir(&format!("finalization-{name}")))
}

/// A sink retaining every Archive Finalization progress account, as
/// `completed/total ok=succeeded failed=failed`, in a log probes also write.
struct ProgressLog(Log);

impl RunObservationSink for ProgressLog {
    fn record_phase(&self, phase: &RunPhaseRecord) {
        if let (RunPhase::ArchiveFinalization, Some(progress)) = (phase.phase(), phase.progress()) {
            self.0.push(format!(
                "progress {}/{} ok={} failed={}",
                progress.completed(),
                progress.total(),
                progress.succeeded(),
                progress.failed()
            ));
        }
    }

    // Archive Finalization reports no Run Failures or diagnostics; the run's
    // other phases' stay in its Run Evidence.
    fn record_failure(&self, _: &RunFailure) {}

    fn record_diagnostic(&self, _: &RunDiagnostic) {}
}

/// An ordered log shared by sinks and probes.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn push(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }

    fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    /// The progress accounts, in publication order.
    fn progress(&self) -> Vec<String> {
        self.entries()
            .into_iter()
            .filter(|entry| entry.starts_with("progress"))
            .collect()
    }
}

/// A volume probe answering `probe` for every Mod Root's free space; its
/// volumes are unknown.
fn capacity(probe: impl Fn(&Path) -> Option<u64> + Send + Sync + 'static) -> FakeVolumeProbe {
    FakeVolumeProbe::default().with_capacity(probe)
}

/// The canonical 49-byte SSE Dummy Plugin bytes.
fn sse_dummy_plugin() -> &'static [u8] {
    ArchiveRules::get(Game::Sse).dummy_plugin
}

/// One Archive Finalization run's configuration; scenarios override only what
/// they depend on. The settings default to the options model's.
struct Finalizer {
    archive_rules: ArchiveRules,
    writer: FakeArchiveWriter,
    reader: FakeArchiveReader,
    /// Answers free space and volume identities; scenarios set the knobs
    /// they depend on through [`capacity`] and
    /// [`FakeVolumeProbe::with_volumes`].
    probe: FakeVolumeProbe,
    settings: ArchiveFinalizationChoices,
    /// When set, the run requests only Texture work.
    no_archive_creation: bool,
    /// The Selected Profile's Packing Exclusions, as the profile writes them.
    files_to_not_pack: Vec<String>,
    /// Asset backend configuration, for a scenario that requests Texture work
    /// and acts from it; by default it runs through a no-op backend.
    assets: ScriptedToolset,
    /// The run's cancellation token; a fake the phase calls may cancel a
    /// clone of it mid-phase.
    stop: CancellationToken,
}

impl Default for Finalizer {
    fn default() -> Self {
        Self {
            archive_rules: ArchiveRules::for_profile(Game::Sse, None),
            writer: FakeArchiveWriter::default(),
            reader: FakeArchiveReader::default(),
            probe: FakeVolumeProbe::default(),
            settings: ArchiveFinalizationChoices::default(),
            no_archive_creation: false,
            files_to_not_pack: Vec::new(),
            assets: ScriptedToolset::default(),
            stop: CancellationToken::default(),
        }
    }
}

/// One finished run and the fakes it ran over.
struct Finalized {
    result: OptimizationRunResult,
    /// The run's fakes, whose records outlive it.
    toolset: Arc<ScriptedToolset>,
}

impl Finalized {
    /// The run's Archive Finalization result.
    ///
    /// # Panics
    ///
    /// When the run never reached Archive Finalization.
    fn finalization(&self) -> &ArchiveFinalizationResult {
        self.result
            .archive_finalization()
            .unwrap_or_else(|| panic!("no Archive Finalization: {:?}", self.result.failures()))
    }

    /// The Archive Finalization phase's progress account, or `None` when it
    /// recorded no output total.
    fn progress(&self) -> Option<RunProgress> {
        self.result
            .phase(RunPhase::ArchiveFinalization)
            .and_then(RunPhaseRecord::progress)
    }

    /// Whether the run's Safety Cleanup, and every attempt's, failed nothing.
    fn cleaned_up(&self) -> bool {
        self.result.cleanup_failures().is_empty()
    }

    /// Drops the run's fakes, and with them whatever their hooks hold, such
    /// as a scenario's file handle; the run's result stays readable.
    fn release_fakes(&mut self) {
        self.toolset = Arc::default();
    }

    /// The run's Mutation Summaries of Archive Finalization's own effects.
    fn finalization_summaries(&self) -> Vec<&MutationSummary> {
        self.result
            .mutation_summaries()
            .iter()
            .filter(|summary| summary.kind == MutationKind::ArchiveFinalization)
            .collect()
    }
}

impl Finalizer {
    /// Runs one Apply run over `roots`, which must be one Mod Root or every
    /// child Mod Root of one mods directory.
    fn run(self, roots: &[PathBuf]) -> Finalized {
        self.run_observed(roots, None)
    }

    /// [`Self::run`], publishing the run's live facts to `observations`.
    fn run_observed(
        self,
        roots: &[PathBuf],
        observations: Option<&dyn RunObservationSink>,
    ) -> Finalized {
        let run = self.request(roots);
        let configuration = run.configuration(ScriptedToolset {
            archive_rules: self.archive_rules,
            reader: Arc::new(self.reader),
            volume_probe: Arc::new(self.probe),
            writer: Arc::new(self.writer),
            ..self.assets
        });
        let result = run.execute(&configuration, observations, &self.stop);
        // Preparing resolved exactly the scenario's roots, in its order, so
        // every root-indexed assertion means what it says.
        assert_eq!(result.mod_roots(), roots, "{:?}", result.failures());
        Finalized {
            result,
            toolset: configuration.toolset,
        }
    }

    /// The run over `roots` with this configuration's work, Packing
    /// Exclusions and settings.
    fn request(&self, roots: &[PathBuf]) -> ArchiveRunRequest {
        let run = match roots {
            [root] => ArchiveRunRequest::new(root),
            _ => {
                let parent = roots[0].parent().unwrap();
                assert!(roots.iter().all(|root| root.parent() == Some(parent)));
                ArchiveRunRequest::over_mods(parent)
            }
        };
        let mut work = vec![RequestedWork::NativeTextureOptimization];
        if !self.no_archive_creation {
            work.push(RequestedWork::ArchiveCreation);
        }
        run.with_work(work)
            .with_archive_extension(self.archive_rules.extension)
            .with_packing_exclusions(self.files_to_not_pack.clone())
            .with_archive_finalization(self.settings)
    }

    /// The staging estimate the phase reports when `root` has no capacity at
    /// all: one planned output's estimate plus its plugin reserve.
    ///
    /// It runs a separate run over `root` with this configuration's settings,
    /// exclusions and Archive Rules, which a shortage leaves unmutated.
    fn reported_estimate(&self, root: &Path) -> u64 {
        // A lone Mod Root carries the whole demand, so its volume is never
        // looked up and the finalizer's own volume answers are not needed.
        let estimating = Finalizer {
            archive_rules: self.archive_rules,
            probe: capacity(|_| Some(0)),
            settings: self.settings,
            files_to_not_pack: self.files_to_not_pack.clone(),
            ..Finalizer::default()
        };
        let run = estimating.run(&[root.to_path_buf()]);
        assert!(run.cleaned_up());
        let result = run.finalization();
        let failure = result
            .attempts
            .first()
            .map_or(result.failure.as_ref(), |attempt| attempt.outcome.failure());
        failure
            .and_then(OperationFailure::capacity_shortage)
            .expect("the phase reports a capacity shortage")
            .required
    }
}

/// The Dummy Plugin of the root `root`, as the phase names it.
fn root_plugin(root: &Path) -> PathBuf {
    let name = root.file_name().unwrap().to_str().unwrap();
    root.join(format!("{name}.esp"))
}

/// Writes a real plugin at `root`'s own plugin name, so its Archives load
/// without a Dummy Plugin: a scenario that turns Dummy Plugins off to keep
/// plugin publication out of the picture still packs and deletes its
/// sources (audit FS-4). The name is the one planning already gives the
/// root's Archives, so they keep their names.
fn real_plugin(root: &Path) {
    write_file(&root_plugin(root), b"a real plugin");
}

/// The entries directly in `root` whose names differ only in case, which
/// the game, under Windows, Wine or Proton, would see as one name.
fn case_twins(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    names
        .windows(2)
        .filter(|pair| pair[0].eq_ignore_ascii_case(&pair[1]))
        .map(|pair| format!("{} / {}", pair[0], pair[1]))
        .collect()
}

/// Whether the fake reader can read `archive` back.
fn reads_back(archive: &Path) -> bool {
    FakeArchiveReader::default().list_entries(archive).is_ok()
}

/// Creates a file symlink, or reports that this host cannot.
fn symlink(target: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(target, link).is_ok()
}

/// Opens `path` for reading, sharing only `share` with other handles.
fn hold(path: &Path, share: u32) -> File {
    OpenOptions::new()
        .read(true)
        .share_mode(share)
        .open(path)
        .unwrap()
}

/// Origin: finalizationCapacityChecks (all four rows). Each output fits by
/// itself, but the phase checks its shared volume as a whole, and each
/// attempt rechecks its own estimate, grown sources included. A rejection
/// keeps its sources, publishes no Dummy Plugin and stops pruning; unknown
/// capacity proceeds.
#[test]
fn capacity_shortages_stop_before_mutation() {
    for (scenario, name) in [
        (0, "late-root-shortage"),
        (1, "unknown-capacity"),
        (2, "capacity-disappears"),
        (3, "source-grows-after-planning"),
    ] {
        let parent = scratch(&format!("capacity-{name}"));
        let roots = [parent.join("mod-a"), parent.join("mod-b")];
        for root in &roots {
            write_file(&root.join("meshes/asset.nif"), &[b'x'; 8192]);
            std::fs::create_dir(root.join("empty")).unwrap();
        }
        let mut finalizer = Finalizer::default();
        // Identical roots plan identical outputs, so one estimate stands for both.
        let estimate = finalizer.reported_estimate(&roots[0]);
        let grown = AtomicBool::new(false);
        let (first, second) = (roots[0].clone(), roots[1].clone());
        let probe = capacity(move |root| {
            if scenario == 1 {
                return None;
            }
            // Each output fits alone, but not the shared phase at the later root.
            if scenario == 0 && root == second {
                return Some(estimate);
            }
            // The first probe follows planning, which froze the later estimate.
            if scenario == 3 && !grown.swap(true, Ordering::SeqCst) {
                write_file(&second.join("meshes/asset.nif"), &vec![b'y'; 1 << 20]);
            }
            if !archives_in(&first).is_empty() {
                return Some(if scenario == 3 { estimate } else { 0 });
            }
            Some(UNLIMITED)
        });
        // Both roots share one volume, so the phase sums both outputs.
        finalizer.probe = probe.with_volumes(|_| Some("shared-volume".to_owned()));
        let run = finalizer.run(&roots);

        let result = run.finalization();
        assert!(result.safe_to_continue, "{name}");
        assert!(!result.cancelled, "{name}");
        let progress = run.progress().unwrap();
        assert_eq!(progress.total(), 2, "{name}");
        assert_eq!(progress.completed(), result.attempts.len(), "{name}");
        let committed = match scenario {
            0 => 0,
            1 => 2,
            _ => 1,
        };
        for (index, root) in roots.iter().enumerate() {
            let done = index < committed;
            assert_eq!(archives_in(root).len(), usize::from(done), "{name} {index}");
            assert_eq!(root.join("meshes/asset.nif").exists(), !done, "{name}");
            assert_eq!(root.join("empty").exists(), scenario != 1, "{name}");
            // The Dummy Plugin is published with its output, never before a
            // rejected one.
            assert_eq!(root_plugin(root).exists(), done, "{name}");
            if !done {
                assert!(!root.join(".cao-staging").exists(), "{name}");
            }
        }
        if scenario != 1 {
            let rejected = result.attempts.last().unwrap();
            assert_eq!(
                rejected.outcome.failure_category(),
                Some(ArchiveFinalizationFailure::InsufficientCapacity),
                "{name}"
            );
            assert_eq!(rejected.outcome.mutation(), MutationState::None);
            // Every rejection is at the later root: its preflight or attempt.
            assert_eq!(rejected.mod_root, roots[1]);
            let failure = rejected.outcome.failure().unwrap();
            let shortage = failure.capacity_shortage().expect(name);
            assert_eq!(shortage.root, roots[1], "{name}");
            assert_eq!(failure.detail(), shortage.to_string(), "{name}");
            match scenario {
                // The phase checks both identical outputs on the shared volume.
                0 => assert_eq!(
                    (shortage.required, shortage.available),
                    (2 * estimate, estimate),
                    "{name}"
                ),
                // The volume emptied after the first output committed.
                2 => assert_eq!(shortage.available, 0, "{name}"),
                // The grown source outruns the room its planned estimate had.
                _ => assert_eq!(shortage.available, estimate, "{name}"),
            }
            assert!(shortage.required > shortage.available, "{name}");
        }
        assert!(run.cleaned_up());
    }
}

/// Origin: finalizationCapacityIsGroupedByVolume. Roots on different volumes
/// each need only their own output's allowance.
#[test]
fn capacity_is_grouped_by_volume() {
    let parent = scratch("capacity-by-volume");
    let roots = [parent.join("mod-a"), parent.join("mod-b")];
    for root in &roots {
        write_file(&root.join("textures/asset.dds"), b"source bytes");
    }
    let mut finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            delete_sources: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let estimate = finalizer.reported_estimate(&roots[0]);
    let first = roots[0].clone();
    finalizer.probe = capacity(move |_| Some(estimate)).with_volumes(move |root| {
        Some(
            if root == first {
                "first-volume"
            } else {
                "second-volume"
            }
            .to_owned(),
        )
    });
    let run = finalizer.run(&roots);

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 2);
    assert!(result.safe_to_continue);
    assert_eq!(result.failure, None);
    for attempt in &result.attempts {
        assert!(attempt.succeeded(), "{:?}", attempt.outcome);
        assert!(attempt.archive_path.exists());
    }
    assert!(run.cleaned_up());
}

/// Origin: idleUnknownVolumeDoesNotInflateCapacity. A root with no planned
/// writes and an unknown volume cannot share another volume's work.
#[test]
fn an_idle_root_of_unknown_volume_does_not_inflate_capacity() {
    let parent = scratch("idle-unknown-volume");
    let roots = [
        parent.join("mod-a"),
        parent.join("mod-b"),
        parent.join("mod-idle"),
    ];
    for root in &roots[..2] {
        write_file(&root.join("textures/asset.dds"), b"source bytes");
        real_plugin(root);
    }
    std::fs::create_dir(&roots[2]).unwrap();
    let mut finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let estimate = finalizer.reported_estimate(&roots[0]);
    let (first, idle) = (roots[0].clone(), roots[2].clone());
    let idle_root = idle.clone();
    finalizer.probe = capacity(move |root| Some(if root == idle { 0 } else { estimate }))
        .with_volumes(move |root| {
            (root != idle_root).then(|| {
                if root == first {
                    "first-volume"
                } else {
                    "second-volume"
                }
                .to_owned()
            })
        });
    let run = finalizer.run(&roots);

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 2);
    assert_eq!(result.failure, None);
    assert!(result.attempts.iter().all(|attempt| attempt.succeeded()));
    assert!(run.cleaned_up());
}

/// Rust-only, for #592: a volume probe that panics is an unknown volume, not
/// an Unexpected Exception, so the phase proceeds. Its root is checked against
/// the whole phase's estimate: with room for one output each root would fit
/// on its own volume, as in `capacity_is_grouped_by_volume`, but the root on
/// the unknown volume is rejected before mutation.
#[test]
fn a_panicking_volume_probe_is_an_unknown_volume() {
    for shortage in [false, true] {
        let parent = scratch(&format!("volume-panic-{shortage}"));
        let roots = [parent.join("mod-a"), parent.join("mod-b")];
        for root in &roots {
            write_file(&root.join("textures/asset.dds"), b"source bytes");
        }
        let mut finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: false,
                compress: false,
                delete_sources: false,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let estimate = finalizer.reported_estimate(&roots[0]);
        let available = if shortage { estimate } else { UNLIMITED };
        let first = roots[0].clone();
        finalizer.probe = capacity(move |_| Some(available)).with_volumes(move |root| {
            assert!(*root != first, "the volume query failed");
            Some("second-volume".to_owned())
        });
        let run = finalizer.run(&roots);

        let result = run.finalization();
        assert_eq!(result.failure, None, "{shortage}");
        assert!(result.safe_to_continue, "{shortage}");
        if shortage {
            assert_eq!(result.attempts.len(), 1, "{shortage}");
            let rejected = &result.attempts[0];
            assert_eq!(
                rejected.outcome.failure_category(),
                Some(ArchiveFinalizationFailure::InsufficientCapacity)
            );
            assert_eq!(rejected.mod_root, roots[0]);
            assert_eq!(rejected.outcome.mutation(), MutationState::None);
            assert!(roots.iter().all(|root| archives_in(root).is_empty()));
        } else {
            assert_eq!(result.attempts.len(), 2);
            for attempt in &result.attempts {
                assert!(attempt.succeeded(), "{:?}", attempt.outcome);
                assert!(attempt.archive_path.exists());
            }
        }
        assert!(run.cleaned_up());
    }
}

/// Rust-only, for #592: a free-space probe that panics is unknown capacity,
/// which never fails the phase's check or an attempt's recheck.
#[test]
fn a_panicking_capacity_probe_is_unknown_capacity() {
    let parent = scratch("capacity-panic");
    let root = parent.join("mod");
    write_file(&root.join("textures/asset.dds"), b"source bytes");
    let finalizer = Finalizer {
        probe: capacity(|_| panic!("the free-space query failed")),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.failure, None);
    assert!(result.safe_to_continue);
    assert_eq!(result.attempts.len(), 1);
    assert!(
        result.attempts[0].succeeded(),
        "{:?}",
        result.attempts[0].outcome
    );
    assert_eq!(archives_in(&root).len(), 1);
    assert!(root_plugin(&root).exists());
    assert!(run.cleaned_up());
}

/// Origin: dummyCapacityDecreasesAfterEachRoot. Plugin maintenance rechecks
/// only the allowance the remaining roots still need, and each root's volume
/// is queried once.
#[test]
fn the_plugin_allowance_shrinks_after_each_root() {
    let parent = scratch("dummy-capacity");
    let roots = [parent.join("mod-a"), parent.join("mod-b")];
    for root in &roots {
        write_file(&root.join("existing.bsa"), b"retained archive");
    }
    let first_plugin = roots[0].join("existing.esp");
    let probed_plugin = first_plugin.clone();
    let queries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&queries);
    let finalizer = Finalizer {
        probe: capacity(move |_| {
            Some(std::fs::metadata(&probed_plugin).map_or(UNLIMITED, |metadata| metadata.len()))
        })
        .with_volumes(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Some("shared-volume".to_owned())
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(&roots);

    let result = run.finalization();
    assert_eq!(result.failure, None);
    assert!(result.attempts.is_empty());
    assert_eq!(run.progress().unwrap().total(), 0);
    assert_eq!(queries.load(Ordering::SeqCst), roots.len());
    for root in &roots {
        assert!(root.join("existing.esp").exists());
    }
    assert!(run.cleaned_up());
}

/// Origin: finalizationCapacityWithoutOutputs. A plugin-only shortage is a
/// phase-level failure with no invented output progress, and no pruning.
#[test]
fn a_plugin_only_shortage_fails_the_phase_without_progress() {
    let root = scratch("capacity-without-outputs").join("mod");
    write_file(&root.join("existing.bsa"), b"retained archive");
    std::fs::create_dir(root.join("empty")).unwrap();
    let finalizer = Finalizer {
        probe: capacity(|_| Some(0)),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(
        result.failure_category(),
        Some(ArchiveFinalizationFailure::InsufficientCapacity)
    );
    assert!(result.attempts.is_empty());
    assert!(result.safe_to_continue);
    // The phase-level failure carries its shortage like an attempt's does:
    // the root's plugin allowance against no room at all.
    let failure = result.failure.as_ref().unwrap();
    let shortage = failure.capacity_shortage().expect("a capacity shortage");
    assert_eq!(shortage.root, root);
    assert_eq!(shortage.available, 0);
    assert!(shortage.required > 0);
    assert_eq!(failure.detail(), shortage.to_string());
    let progress = run.progress().unwrap();
    assert_eq!((progress.completed(), progress.total()), (0, 0));
    assert!(root.join("empty").exists());
    assert!(!root.join("existing.esp").exists());
    assert!(!root.join(".cao-staging").exists());
    assert!(run.cleaned_up());
}

/// Origin: disappearingLoadingPluginCapacityIsReserved (both rows). A
/// Loading Plugin seen while planning can vanish, so both the phase
/// preflight and the attempt reserve room for the fallback Dummy Plugin.
#[test]
fn a_disappearing_loading_plugin_keeps_its_fallback_reserved() {
    for shortage_at_preflight in [true, false] {
        let root = scratch(&format!("disappearing-plugin-{shortage_at_preflight}")).join("mod");
        let source = root.join("textures/asset.dds");
        write_file(&source, b"source bytes");
        let earlier_plugin = root.join("mod.esm");
        write_file(&earlier_plugin, b"existing loading plugin");
        let mut finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                compress: false,
                create_dummy_plugins: false,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        // Without dummies the estimate is the Archive's alone.
        let archive_only = finalizer.reported_estimate(&root);
        finalizer.settings.create_dummy_plugins = true;
        let queries = AtomicUsize::new(0);
        let vanishing = earlier_plugin.clone();
        finalizer.probe = capacity(move |_| {
            // Planning saw the Loading Plugin; it disappears before any mutation.
            if queries.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = std::fs::remove_file(&vanishing);
                if !shortage_at_preflight {
                    return Some(UNLIMITED);
                }
            }
            Some(archive_only)
        });
        let run = finalizer.run(std::slice::from_ref(&root));

        let result = run.finalization();
        assert!(!earlier_plugin.exists());
        assert_eq!(result.attempts.len(), 1);
        assert_eq!(
            result.attempts[0].outcome.failure_category(),
            Some(ArchiveFinalizationFailure::InsufficientCapacity)
        );
        // The fallback's reserve is what lifts the demand past the Archive's.
        let shortage = result.attempts[0]
            .outcome
            .failure()
            .and_then(OperationFailure::capacity_shortage)
            .expect("a capacity shortage");
        assert_eq!(shortage.available, archive_only);
        assert!(shortage.required > archive_only);
        assert_eq!(result.attempts[0].outcome.mutation(), MutationState::None);
        assert!(result.mutations.is_empty());
        assert!(archives_in(&root).is_empty());
        assert!(!root.join("mod.esp").exists());
        assert!(source.exists());
        assert!(run.cleaned_up());
    }
}

/// Cancellation observed synchronously upon entering Archive Finalization
/// stops the run before planning, recording no output total or mutation.
#[test]
fn cancelled_planning_records_no_output_total() {
    let root = scratch("planning-cancelled").join("mod");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    let finalizer = Finalizer::default();
    let stop = finalizer.stop.clone();
    let sink = RecordingSink::with_hook(move |observed| {
        if let Observed::Phase(record) = observed
            && record.phase() == RunPhase::ArchiveFinalization
        {
            stop.cancel();
        }
    });
    let run = finalizer.run_observed(std::slice::from_ref(&root), Some(&sink));

    assert_eq!(run.result.outcome(), RunOutcome::Cancelled);
    assert!(run.result.cancellation_observed());
    assert!(run.result.failures().is_empty());
    assert!(run.result.archive_finalization().is_none());
    assert_eq!(run.progress(), None);
    assert!(source.exists());
    assert!(!root.join(".cao-staging").exists());
    assert!(run.cleaned_up());
}

/// Origin: finalizationFreezesTotalAndCancelsBetweenOutputs (all four rows).
/// The output total is recorded before any mutation, each attempt before the
/// next starts, and cancellation is observed between outputs and inside an
/// attempt's Archive write, never after it; pruning waits for the whole plan.
/// A cancellation during an attempt's capacity recheck therefore stops that
/// attempt at its write, before any mutation (audit BE-8): C++, which had no
/// cancellation inside an attempt, let it finish.
#[test]
fn the_total_is_frozen_and_cancellation_falls_between_outputs() {
    for cancel_after in [Some(0), Some(1), Some(2), None] {
        let parent = scratch(&format!("cancel-between-{cancel_after:?}"));
        let roots = [parent.join("mod-a"), parent.join("mod-b")];
        for root in &roots {
            write_file(&root.join("textures/asset.dds"), b"source bytes");
            real_plugin(root);
        }
        let log = Log::default();
        let sink = ProgressLog(log.clone());
        let frozen_before_mutation = Arc::new(AtomicBool::new(false));
        let first_recorded_before_second = Arc::new(AtomicBool::new(false));
        let mut finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: false,
                compress: false,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let (frozen, recorded) = (
            Arc::clone(&frozen_before_mutation),
            Arc::clone(&first_recorded_before_second),
        );
        let (probe_roots, probe_log, stop) = (roots.clone(), log.clone(), finalizer.stop.clone());
        let probes = AtomicUsize::new(0);
        // One phase preflight per root, then one recheck per attempt.
        // Stopping during an attempt's recheck stops that attempt at its
        // write, before it publishes anything.
        finalizer.probe = capacity(move |_| {
            let probe = probes.fetch_add(1, Ordering::SeqCst) + 1;
            if probe == 1 {
                frozen.store(
                    probe_log.progress() == ["progress 0/2 ok=0 failed=0"]
                        && probe_roots.iter().all(|root| {
                            archives_in(root).is_empty()
                                && !root.join(".cao-staging").exists()
                                && root.join("textures/asset.dds").exists()
                        }),
                    Ordering::SeqCst,
                );
            }
            if probe == 4 {
                recorded.store(
                    probe_log.progress().len() == 2 && archives_in(&probe_roots[0]).len() == 1,
                    Ordering::SeqCst,
                );
            }
            if cancel_after.is_some_and(|after| probe == 2 + after) {
                stop.cancel();
            }
            Some(UNLIMITED)
        });
        let run = finalizer.run_observed(&roots, Some(&sink));

        let label = format!("{cancel_after:?}");
        assert!(frozen_before_mutation.load(Ordering::SeqCst), "{label}");
        // `Some(0)` cancels during the second root's preflight, before any
        // attempt; `Some(k)` otherwise cancels during attempt k's recheck, so
        // the k - 1 attempts before it finish.
        let attempted = cancel_after.map_or(2, |after| after.saturating_sub(1));
        if attempted == 2 {
            assert!(
                first_recorded_before_second.load(Ordering::SeqCst),
                "{label}"
            );
        }
        let result = run.finalization();
        for root in &roots {
            // Pruning belongs to finalization and waits for the whole plan.
            assert_eq!(
                root.join("textures").exists(),
                cancel_after.is_some(),
                "{label}"
            );
        }
        assert_eq!(result.attempts.len(), attempted, "{label}");
        assert_eq!(result.cancelled, cancel_after.is_some(), "{label}");
        assert!(result.safe_to_continue);
        let expected: Vec<String> = (0..=attempted)
            .map(|index| format!("progress {index}/2 ok={index} failed=0"))
            .collect();
        assert_eq!(log.progress(), expected, "{label}");
        for (index, root) in roots.iter().enumerate() {
            let done = index < attempted;
            assert_eq!(archives_in(root).len(), usize::from(done), "{label}");
            assert_eq!(root.join("textures/asset.dds").exists(), !done, "{label}");
            if done {
                let attempt = &result.attempts[index];
                assert!(attempt.succeeded(), "{:?}", attempt.outcome);
                assert_eq!(attempt.mod_root, *root);
                assert_eq!(attempt.outcome.mutation(), MutationState::Committed);
                assert!(reads_back(&attempt.archive_path));
            }
        }
        assert!(run.cleaned_up());
    }
}

/// Origin: cancellationPreservesCommittedArchiveLoadingPlugin. A committed
/// output keeps its Loading Plugin when cancellation leaves later outputs
/// unattempted, and planning itself publishes none. The cancel arrives once
/// the first Archive is written: past its write an attempt observes no
/// cancellation, so it publishes, creates its plugin and deletes its sources
/// atomically (audit BE-8).
#[test]
fn cancellation_keeps_the_committed_archive_loadable() {
    let parent = scratch("cancel-keeps-plugin");
    let roots = [parent.join("mod-a"), parent.join("mod-b")];
    for root in &roots {
        write_file(&root.join("textures/asset.dds"), b"source bytes");
    }
    let no_plugin_before_attempts = Arc::new(AtomicBool::new(false));
    let mut finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let (flag, probe_roots, stop) = (
        Arc::clone(&no_plugin_before_attempts),
        roots.clone(),
        finalizer.stop.clone(),
    );
    let probes = AtomicUsize::new(0);
    finalizer.probe = capacity(move |_| {
        let probe = probes.fetch_add(1, Ordering::SeqCst) + 1;
        if probe == 1 {
            flag.store(
                probe_roots.iter().all(|root| !root_plugin(root).exists()),
                Ordering::SeqCst,
            );
        }
        Some(UNLIMITED)
    });
    // Only the first output is written before the cancel is seen.
    finalizer.writer.after_write = Some(Box::new(move |_| stop.cancel()));
    let run = finalizer.run(&roots);

    assert!(no_plugin_before_attempts.load(Ordering::SeqCst));
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(result.cancelled);
    assert!(result.attempts[0].succeeded());
    assert!(reads_back(&result.attempts[0].archive_path));
    assert!(!roots[0].join("textures/asset.dds").exists());
    assert!(root_plugin(&roots[0]).exists());
    assert!(roots[1].join("textures/asset.dds").exists());
    assert!(archives_in(&roots[1]).is_empty());
    assert!(!root_plugin(&roots[1]).exists());
    assert!(run.cleaned_up());
}

/// Audit BE-8: cancellation is observed inside an Archive write, between its
/// sources, so Cancel no longer waits for a whole Archive to be read and
/// compressed. The write stops before anything is published: its staged
/// Archive is abandoned, no plugin is created, every source stays, and the
/// output counts as never attempted, as one cancellation reached first does.
#[test]
fn cancellation_stops_an_archive_write_before_anything_is_published() {
    let parent = scratch("cancel-inside-write");
    let roots = [parent.join("mod-a"), parent.join("mod-b")];
    for root in &roots {
        write_file(&root.join("textures/one.dds"), b"first source");
        write_file(&root.join("textures/two.dds"), b"second source");
    }
    let mut finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let stop = finalizer.stop.clone();
    let reads = AtomicUsize::new(0);
    // The first output's second source: its first has already been read.
    finalizer.writer.before_source_read = Some(Box::new(move |_| {
        if reads.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
            stop.cancel();
        }
    }));

    let run = finalizer.run(&roots);

    let result = run.finalization();
    assert!(result.cancelled);
    assert!(result.attempts.is_empty(), "{:?}", result.attempts);
    assert!(result.safe_to_continue);
    for root in &roots {
        assert!(archives_in(root).is_empty(), "{}", root.display());
        assert!(!root_plugin(root).exists());
        assert!(root.join("textures/one.dds").exists());
        assert!(root.join("textures/two.dds").exists());
    }
    assert!(run.cleaned_up());
}

/// Origin: finalizationCancelsPluginCleanupBetweenRoots.
#[test]
fn cancellation_stops_plugin_maintenance_between_roots() {
    let parent = scratch("cancel-plugin-maintenance");
    let roots = [parent.join("mod-a"), parent.join("mod-b")];
    for root in &roots {
        write_file(&root.join("existing.bsa"), b"retained archive");
        std::fs::create_dir_all(root.join("empty/nested")).unwrap();
    }
    let first_plugin = roots[0].join("existing.esp");
    let second_plugin = roots[1].join("existing.esp");
    let mut finalizer = Finalizer::default();
    let (second, probed_plugin, stop) = (
        roots[1].clone(),
        first_plugin.clone(),
        finalizer.stop.clone(),
    );
    finalizer.probe = capacity(move |root| {
        if root == second && probed_plugin.exists() {
            stop.cancel();
        }
        Some(UNLIMITED)
    });
    let run = finalizer.run(&roots);

    let result = run.finalization();
    assert!(result.attempts.is_empty());
    assert!(result.cancelled);
    assert!(result.safe_to_continue);
    assert!(first_plugin.exists());
    assert!(!second_plugin.exists());
    for root in &roots {
        assert!(root.join("empty/nested").exists());
    }
    assert!(run.cleaned_up());
}

/// Origin: finalizationRetainsPluginMutations (the creating row). A Dummy
/// Plugin created for an existing Archive is a mutation fact even with zero
/// planned outputs; with Dummy Plugins off, the same root's exact Dummy
/// Plugin is left alone and there is no fact at all (audit FS-4).
#[test]
fn plugin_actions_for_existing_archives_are_mutation_facts() {
    for create_dummies in [true, false] {
        let root = scratch(&format!("plugin-mutations-{create_dummies}")).join("mod");
        write_file(&root.join("existing.bsa"), b"retained archive");
        let plugin = root.join("existing.esp");
        if !create_dummies {
            write_file(&plugin, sse_dummy_plugin());
        }
        let finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: create_dummies,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let run = finalizer.run(std::slice::from_ref(&root));

        let result = run.finalization();
        assert!(result.attempts.is_empty());
        assert_eq!(result.failure, None);
        assert!(result.safe_to_continue);
        assert!(plugin.exists());
        assert!(run.cleaned_up());
        let progress = run.progress().unwrap();
        assert_eq!(progress.total(), 0);
        if !create_dummies {
            assert!(result.mutations.is_empty(), "{:?}", result.mutations);
            assert_eq!(std::fs::read(&plugin).unwrap(), sse_dummy_plugin());
            continue;
        }
        assert_eq!(result.mutations.len(), 1);
        let mutation = &result.mutations[0];
        assert_eq!(mutation.mod_root, root);
        assert_eq!(mutation.path, plugin);
        assert_eq!(
            mutation.kind,
            ArchiveFinalizationMutationKind::PluginCreation
        );
        assert_eq!(mutation.mutation, MutationState::Committed);
        assert_eq!(mutation.count, 1);
        let summaries = run.finalization_summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].committed, 1);
    }
}

/// Audit FS-4. With Dummy Plugins off, no plugin is removed: an exact Dummy
/// Plugin an earlier run made may be all that loads an Archive it packed.
/// Exact, same-size, full, hard-linked and symlinked plugins all stay, and
/// nothing fails.
#[test]
fn without_dummy_plugins_no_plugin_is_removed() {
    let parent = scratch("dummies-off-keeps-plugins");
    let root = parent.join("mod");
    write_file(&root.join("existing.bsa"), b"retained archive");
    let dummy = sse_dummy_plugin().to_vec();
    let mut same_size = dummy.clone();
    same_size[0] ^= 0x5a;
    let exact = root.join("existing.esp");
    let different = root.join("different.esp");
    let full = root.join("full.esm");
    let target = parent.join("outside.bin");
    let hard_linked = root.join("hard.esp");
    let symlinked = root.join("soft.esp");
    write_file(&exact, &dummy);
    write_file(&different, &same_size);
    write_file(&full, b"full loading plugin");
    write_file(&target, &dummy);
    std::fs::hard_link(&target, &hard_linked).unwrap();
    // A host without the symlink privilege still checks every other kind.
    let has_symlink = symlink(&target, &symlinked);
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert!(result.attempts.is_empty());
    assert_eq!(result.failure, None);
    assert!(result.safe_to_continue);
    assert!(result.mutations.is_empty(), "{:?}", result.mutations);
    assert_eq!(std::fs::read(&exact).unwrap(), dummy);
    assert_eq!(std::fs::read(&different).unwrap(), same_size);
    assert_eq!(std::fs::read(&full).unwrap(), b"full loading plugin");
    assert_eq!(std::fs::read(&hard_linked).unwrap(), dummy);
    if has_symlink {
        assert!(std::fs::symlink_metadata(&symlinked).unwrap().is_symlink());
    }
    assert_eq!(std::fs::read(&target).unwrap(), dummy);
    assert!(run.cleaned_up());
}

/// Audit FS-4. With Dummy Plugins off and sources to delete, an output that
/// no plugin loads is not packed at all: its loose files stay, and the run
/// warns with `ArchiveCreationSkipped` naming the Archive and the plugin
/// that would load it. Re-running changes nothing either.
#[test]
fn without_dummy_plugins_an_archive_nothing_loads_is_skipped() {
    let root = scratch("dummies-off-unloadable").join("mod");
    let texture = root.join("textures/asset.dds");
    let mesh = root.join("meshes/asset.nif");
    write_file(&texture, b"texture bytes");
    write_file(&mesh, b"mesh bytes");
    for pass in ["first", "second"] {
        let finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: false,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let run = finalizer.run(std::slice::from_ref(&root));

        assert_eq!(run.result.outcome(), RunOutcome::Succeeded, "{pass}");
        let result = run.finalization();
        assert!(result.attempts.is_empty(), "{pass}: {:?}", result.attempts);
        assert_eq!(result.failure, None, "{pass}");
        assert!(
            result.mutations.is_empty(),
            "{pass}: {:?}",
            result.mutations
        );
        assert_eq!(run.progress().unwrap().total(), 0, "{pass}");
        assert_eq!(std::fs::read(&texture).unwrap(), b"texture bytes", "{pass}");
        assert_eq!(std::fs::read(&mesh).unwrap(), b"mesh bytes", "{pass}");
        let skipped: Vec<_> = run
            .result
            .diagnostics()
            .iter()
            .filter(|diagnostic| diagnostic.code == RunDiagnosticCode::ArchiveCreationSkipped)
            .collect();
        // One per planned output: the Standard and the Textures Archive.
        assert_eq!(skipped.len(), 2, "{pass}: {skipped:?}");
        for diagnostic in &skipped {
            assert_eq!(diagnostic.path, root, "{pass}");
            assert!(
                diagnostic
                    .detail
                    .contains(&root.join("mod.esp").display().to_string()),
                "{pass}: {}",
                diagnostic.detail
            );
        }
        let archives: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".bsa"))
            .collect();
        assert!(archives.is_empty(), "{pass}: {archives:?}");
        assert!(run.cleaned_up(), "{pass}");
    }
}

/// Audit FS-4. With Dummy Plugins off, a real plugin that loads the output
/// still lets it be packed and its sources deleted, and the plugin is left
/// as it was. Keeping the sources instead needs no plugin at all.
#[test]
fn without_dummy_plugins_a_loaded_archive_is_still_packed() {
    for delete_sources in [true, false] {
        let parent = scratch(&format!("dummies-off-loaded-{delete_sources}"));
        let root = parent.join("mod");
        let mesh = root.join("meshes/asset.nif");
        write_file(&mesh, b"mesh bytes");
        let plugin = root.join("Real.esp");
        if delete_sources {
            write_file(&plugin, b"a real plugin");
        }
        let finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: false,
                delete_sources,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let run = finalizer.run(std::slice::from_ref(&root));

        let result = run.finalization();
        assert_eq!(result.attempts.len(), 1, "{delete_sources}");
        assert!(
            result.attempts[0].succeeded(),
            "{delete_sources}: {:?}",
            result.attempts[0].outcome
        );
        let expected = if delete_sources {
            "Real.bsa"
        } else {
            "mod.bsa"
        };
        assert_eq!(result.attempts[0].archive_path, root.join(expected));
        assert!(reads_back(&result.attempts[0].archive_path));
        assert_eq!(mesh.exists(), !delete_sources);
        assert!(
            !root_plugin(&root).exists(),
            "{delete_sources}: no Dummy Plugin"
        );
        if delete_sources {
            assert_eq!(std::fs::read(&plugin).unwrap(), b"a real plugin");
        }
        assert!(
            !run.result
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code == RunDiagnosticCode::ArchiveCreationSkipped)
        );
        assert!(run.cleaned_up());
    }
}

/// Audit FS-4. With Dummy Plugins off, the attempt checks again that a plugin
/// loads the Archive before deleting its sources: one that disappears after
/// planning leaves the committed Archive and every source, as a
/// `PluginCreationFailed` that stops later outputs, and no Dummy Plugin is
/// published in its place.
#[test]
fn without_dummy_plugins_a_plugin_gone_after_planning_keeps_the_sources() {
    let parent = scratch("dummies-off-plugin-gone");
    let root = parent.join("mod");
    let mesh = root.join("meshes/asset.nif");
    write_file(&mesh, b"mesh bytes");
    let plugin = root.join("Real.esp");
    write_file(&plugin, b"a real plugin");
    let moved = parent.join("Real.esp.moved");
    let (probed, aside) = (plugin.clone(), moved.clone());
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            ..ArchiveFinalizationChoices::default()
        },
        // The capacity check runs after planning and before the attempt.
        probe: capacity(move |_| {
            if probed.exists() {
                std::fs::rename(&probed, &aside).unwrap();
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    let attempt = &result.attempts[0];
    let failure = attempt.outcome.failure().expect("an Operation Failure");
    assert_eq!(
        failure.category(),
        ArchiveFinalizationFailure::PluginCreationFailed
    );
    assert_eq!(attempt.outcome.mutation(), MutationState::Committed);
    // A Loading Plugin failure after commit is never safe to continue: the
    // Mod Root changed under the run.
    assert!(!attempt.safe_to_continue());
    assert!(reads_back(&attempt.archive_path));
    assert_eq!(std::fs::read(&mesh).unwrap(), b"mesh bytes");
    assert!(!plugin.exists(), "no Dummy Plugin replaced it");
    assert!(moved.exists());
    assert!(run.cleaned_up());
}

/// In a case-sensitive directory, `MyMod.ESP` still loads `MyMod.bsa`: the
/// recognized names are matched ignoring case, so no Dummy Plugin
/// `MyMod.esp` is published beside it, and with Dummy Plugins off the
/// Archive is still packed and its source deleted.
#[test]
fn a_plugin_in_another_case_loads_its_archive_in_a_case_sensitive_directory() {
    for create_dummies in [true, false] {
        let Some(root) =
            common::case_sensitive_dir(&format!("case-sensitive-plugin-{create_dummies}"))
        else {
            return;
        };
        let mesh = root.join("meshes/asset.nif");
        write_file(&mesh, b"mesh bytes");
        write_file(&root.join("MyMod.ESP"), b"a real plugin");
        let finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: create_dummies,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let run = finalizer.run(std::slice::from_ref(&root));

        let label = format!("dummies {create_dummies}");
        let result = run.finalization();
        assert_eq!(result.attempts.len(), 1, "{label}");
        let attempt = &result.attempts[0];
        assert!(attempt.succeeded(), "{label}: {:?}", attempt.outcome);
        assert_eq!(attempt.archive_path, root.join("MyMod.bsa"), "{label}");
        assert!(!mesh.exists(), "{label}");
        assert!(
            !result
                .mutations
                .iter()
                .any(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation),
            "{label}: {:?}",
            result.mutations
        );
        assert!(!root.join("MyMod.esp").exists(), "{label}");
        assert_eq!(case_twins(&root), Vec::<String>::new(), "{label}");
        assert!(run.cleaned_up());
    }
}

/// In a case-sensitive directory, an existing `Foo.BSA` keeps the new
/// output from being named `Foo.bsa`, and its plugin `Foo.ESP` keeps it
/// from getting a Dummy Plugin `Foo.esp`: nothing CAO writes differs from
/// an existing name only in case.
#[test]
fn an_archive_in_another_case_gets_no_twin_in_a_case_sensitive_directory() {
    let Some(root) = common::case_sensitive_dir("case-sensitive-archive") else {
        return;
    };
    let mesh = root.join("meshes/asset.nif");
    write_file(&mesh, b"mesh bytes");
    write_file(&root.join("Foo.BSA"), b"retained archive");
    write_file(&root.join("Foo.ESP"), b"a real plugin");
    let run = Finalizer::default().run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    let attempt = &result.attempts[0];
    assert!(attempt.succeeded(), "{:?}", attempt.outcome);
    assert_eq!(attempt.archive_path, root.join("Foo0.bsa"));
    assert_eq!(
        std::fs::read(root.join("Foo.BSA")).unwrap(),
        b"retained archive"
    );
    // Only the new Archive needs a Dummy Plugin; `Foo.ESP` loads `Foo.BSA`.
    let created: Vec<_> = result
        .mutations
        .iter()
        .filter(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation)
        .map(|mutation| mutation.path.clone())
        .collect();
    assert_eq!(created, [root.join("Foo0.esp")]);
    assert_eq!(case_twins(&root), Vec::<String>::new());
    assert!(run.cleaned_up());
}

/// In a case-sensitive directory, an Archive spelled in another case that
/// arrives after planning stops the output before publication, which
/// no-replace alone would not: nothing is published, the sources stay, and
/// the run may continue.
#[test]
fn a_late_archive_in_another_case_stops_publication_in_a_case_sensitive_directory() {
    let Some(root) = common::case_sensitive_dir("case-sensitive-late-archive") else {
        return;
    };
    let mesh = root.join("meshes/asset.nif");
    write_file(&mesh, b"mesh bytes");
    write_file(&root.join("MyMod.esp"), b"a real plugin");
    let competitor = root.join("MyMod.BSA");
    let late = competitor.clone();
    let finalizer = Finalizer {
        // The capacity check runs after planning and before the attempt.
        probe: capacity(move |_| {
            if !late.exists() {
                write_file(&late, b"competing creator bytes");
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    let attempt = &result.attempts[0];
    assert_eq!(attempt.archive_path, root.join("MyMod.bsa"));
    assert_eq!(
        attempt.outcome.failure_category(),
        Some(ArchiveFinalizationFailure::CommitFailed)
    );
    assert_eq!(attempt.outcome.mutation(), MutationState::None);
    assert!(attempt.safe_to_continue());
    assert!(!root.join("MyMod.bsa").exists());
    assert_eq!(
        std::fs::read(&competitor).unwrap(),
        b"competing creator bytes"
    );
    assert_eq!(std::fs::read(&mesh).unwrap(), b"mesh bytes");
    assert_eq!(case_twins(&root), Vec::<String>::new());
    assert!(run.cleaned_up());
}

/// A Mod Root holding plugins or Archives whose names differ only in case,
/// as a Linux mod manager's case-sensitive directory can, is reported once
/// with every group, and planning goes on: the output is still packed. On an
/// ordinary directory no such names can exist, so other scenarios see none.
#[test]
fn names_that_differ_only_in_case_are_reported_and_planning_goes_on() {
    let Some(root) = common::case_sensitive_dir("finalization-case-twins") else {
        return;
    };
    write_file(&root.join("meshes/asset.nif"), b"mesh bytes");
    for name in ["Foo.esp", "foo.ESP"] {
        write_file(&root.join(name), b"a real plugin");
    }
    for name in ["Old.bsa", "OLD.BSA"] {
        write_file(&root.join(name), b"an existing archive");
    }
    // A folder that happens to share a name is not a plugin.
    std::fs::create_dir(root.join("FOO.esp")).unwrap();
    let run = Finalizer::default().run(std::slice::from_ref(&root));

    let warnings: Vec<_> = run
        .result
        .diagnostics()
        .iter()
        .filter(|diagnostic| diagnostic.code == RunDiagnosticCode::CaseTwinNames)
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].path, root);
    assert!(
        warnings[0]
            .detail
            .contains("`Foo.esp` and `foo.ESP`; `OLD.BSA` and `Old.bsa`"),
        "{}",
        warnings[0].detail
    );
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(
        result.attempts[0].succeeded(),
        "{:?}",
        result.attempts[0].outcome
    );
    assert!(run.cleaned_up());
}

/// Origin: existingArchivePluginCollisionFailsSafely. A non-plugin entry
/// that takes an existing Archive's plugin name is left alone.
#[test]
fn an_occupied_plugin_name_for_an_existing_archive_fails_safely() {
    let root = scratch("existing-collision").join("mod");
    write_file(&root.join("existing.bsa"), b"retained archive");
    let occupied = root.join("existing.esp");
    let probed = occupied.clone();
    let finalizer = Finalizer {
        // A non-plugin entry takes the Loading Plugin name after planning.
        probe: capacity(move |_| {
            let _ = std::fs::create_dir(&probed);
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert!(result.attempts.is_empty());
    assert_eq!(
        result.failure_category(),
        Some(ArchiveFinalizationFailure::PluginCreationFailed)
    );
    assert!(result.safe_to_continue);
    assert!(result.mutations.is_empty());
    let progress = run.progress().unwrap();
    assert_eq!((progress.completed(), progress.total()), (0, 0));
    assert!(occupied.is_dir());
    assert!(run.cleaned_up());
}

/// Temporary bytes, ours or another run's, are never packed or deleted as
/// packed sources.
#[test]
fn staging_files_are_never_packed() {
    let root = scratch("staging-not-packed").join("mod");
    let nested = root.join("textures/.cao-staging-old/pending.dds");
    write_file(&nested, b"unverified temporary bytes");
    write_file(&root.join("textures/complete.dds"), b"committed bytes");
    real_plugin(&root);
    // Ours: the run's own Asset attempt stages a sibling through
    // `LockedStagedFile::stage_identical`, so core's idempotency check reads it
    // and completes cleanly while abandonment cannot delete it; Safety Cleanup
    // removes it once the guard is dropped after Archive Finalization.
    let staged: Arc<Mutex<Option<LockedStagedFile>>> = Arc::default();
    let staging = Arc::clone(&staged);
    let assets = ScriptedToolset::default().with_asset_hook(move |path, target| {
        let mut staged = staging.lock().unwrap();
        if staged.is_none() {
            *staged = Some(LockedStagedFile::stage_identical(path, target)?);
        }
        Ok(())
    });
    // Once the output's attempt, source deletion included, is recorded, both
    // temporaries must still be there; dropping the guard here lets Safety
    // Cleanup remove the run-owned temporary cleanly.
    let survived = Arc::new(AtomicBool::new(false));
    let recorded_path: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let (flag, temporary, recorded, foreign) = (
        Arc::clone(&survived),
        Arc::clone(&staged),
        Arc::clone(&recorded_path),
        nested.clone(),
    );
    let sink = RecordingSink::with_hook(move |observed| {
        if let Observed::Phase(record) = observed
            && record.phase() == RunPhase::ArchiveFinalization
            && record
                .progress()
                .is_some_and(|progress| progress.completed() == 1)
            && let Some(ours) = temporary.lock().unwrap().take()
        {
            flag.store(ours.path().exists() && foreign.exists(), Ordering::SeqCst);
            *recorded.lock().unwrap() = Some(ours.path().to_path_buf());
            drop(ours);
        }
    });
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        assets,
        ..Finalizer::default()
    };
    let run = finalizer.run_observed(std::slice::from_ref(&root), Some(&sink));

    assert_eq!(run.result.outcome(), RunOutcome::Succeeded);
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(
        result.attempts[0].succeeded(),
        "{:?}",
        result.attempts[0].outcome
    );
    assert!(survived.load(Ordering::SeqCst));
    let ours = recorded_path
        .lock()
        .unwrap()
        .clone()
        .expect("the phase hook observed our staged file");
    assert!(
        !ours.exists(),
        "Safety Cleanup removes the run's staged file"
    );
    assert!(nested.exists());
    assert!(!root.join("textures/complete.dds").exists());
    assert_eq!(
        run.toolset.writer.writes()[0].names,
        ["textures/complete.dds"]
    );
    assert!(!archives_in(&root).is_empty());
    assert!(run.cleaned_up());
}

/// Origin: filesToNotPackAreNeitherPackedNorDeleted. A Packing Exclusion
/// matches case-insensitively, and its file stays loose.
#[test]
fn packing_exclusions_are_neither_packed_nor_deleted() {
    let root = scratch("files-to-not-pack").join("mod");
    let packed = root.join("textures/asset.dds");
    let retained = root.join("textures/keep/asset.dds");
    write_file(&packed, b"packed bytes");
    write_file(&retained, b"retained bytes");
    real_plugin(&root);
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        files_to_not_pack: vec!["TEXTURES/KEEP/".to_owned()],
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(
        result.attempts[0].succeeded(),
        "{:?}",
        result.attempts[0].outcome
    );
    assert!(!packed.exists());
    assert_eq!(std::fs::read(&retained).unwrap(), b"retained bytes");
    let entries = FakeArchiveReader::default()
        .list_entries(&result.attempts[0].archive_path)
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert!(run.cleaned_up());
}

/// **Deviation 16.** A Packing Exclusion matches the path within the Mod
/// Root, never the folders above it, and a rule spelled with backslashes
/// matches too. C++ matched the absolute path, so a mods folder named like a
/// rule (`CalienteTools/` ships in `FilesToNotPack.txt`) kept every mod
/// beneath it loose.
#[test]
fn deviation_16_packing_exclusions_match_within_the_mod_root() {
    let root = scratch("deviation-16").join("CalienteTools").join("mod");
    let packed = root.join("textures/asset.dds");
    let excluded = root.join("CalienteTools/bodyslide.nif");
    let backslashed = root.join("textures/keep/asset.dds");
    write_file(&packed, b"packed bytes");
    write_file(&excluded, b"excluded bytes");
    write_file(&backslashed, b"backslash rule bytes");
    real_plugin(&root);
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        files_to_not_pack: vec!["CalienteTools/".to_owned(), "textures\\keep\\".to_owned()],
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(
        result.attempts[0].succeeded(),
        "{:?}",
        result.attempts[0].outcome
    );
    let names: Vec<_> = run
        .toolset
        .writer
        .writes()
        .into_iter()
        .flat_map(|write| write.names)
        .collect();
    assert_eq!(names, ["textures/asset.dds"]);
    assert!(!packed.exists());
    assert!(excluded.exists());
    assert!(backslashed.exists());
    assert!(run.cleaned_up());
}

/// Origin: failedPackingRetainsSourcesAndExistingArchives. A source that
/// cannot be read fails the output before anything is published.
#[test]
fn a_failed_write_keeps_sources_and_existing_archives() {
    let root = scratch("failed-write").join("mod");
    let available = root.join("textures/available.dds");
    let unavailable = root.join("textures/unavailable.dds");
    let existing = root.join("mod.bsa");
    write_file(&available, b"available source bytes");
    write_file(&unavailable, b"unavailable source bytes");
    write_file(&existing, b"previous archive bytes");
    real_plugin(&root);
    // Deny reads while allowing rename and delete.
    let locked = OpenOptions::new()
        .write(true)
        .share_mode(SHARE_WRITE_DELETE)
        .open(&unavailable)
        .unwrap();
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));
    drop(locked);

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(!result.attempts[0].succeeded());
    assert_eq!(result.attempts[0].outcome.mutation(), MutationState::None);
    assert!(available.exists());
    assert!(unavailable.exists());
    assert_eq!(std::fs::read(&existing).unwrap(), b"previous archive bytes");
    assert!(run.cleaned_up());
}

/// Origin: packedSourceParentJunctionIsRejected. A planned source whose
/// parent became a junction is never read through it.
#[test]
fn a_source_parent_swapped_for_a_junction_fails_the_write() {
    let base = scratch("source-junction");
    let root = base.join("mod");
    let source_parent = root.join("textures");
    let outside = base.join("outside");
    let outside_source = outside.join("armor/asset.dds");
    let retained_parent = root.join("retained-textures");
    write_file(
        &source_parent.join("armor/asset.dds"),
        b"planned source bytes",
    );
    write_file(&outside_source, b"outside source bytes");
    write_file(&outside.join("marker.txt"), b"keep target directory");
    real_plugin(&root);
    let swapped = Arc::new(AtomicBool::new(false));
    let (flag, link, target, moved) = (
        Arc::clone(&swapped),
        source_parent.clone(),
        outside.clone(),
        retained_parent.clone(),
    );
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        // Swap the parent for a junction before the output attempt starts.
        probe: capacity(move |_| {
            if !flag.load(Ordering::SeqCst) && std::fs::rename(&link, &moved).is_ok() {
                junction(&link, &target);
                flag.store(true, Ordering::SeqCst);
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));
    std::fs::remove_dir(&source_parent).unwrap();

    assert!(swapped.load(Ordering::SeqCst));
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert_eq!(
        result.attempts[0].outcome.failure_category(),
        Some(ArchiveFinalizationFailure::WriteFailed)
    );
    assert_eq!(result.attempts[0].outcome.mutation(), MutationState::None);
    assert!(!result.attempts[0].archive_path.exists());
    assert!(retained_parent.join("armor/asset.dds").exists());
    assert_eq!(
        std::fs::read(&outside_source).unwrap(),
        b"outside source bytes"
    );
    assert!(run.cleaned_up());
}

/// Origin: plannedNamesAreDistinctAndCommitPreservesNewDestination. Each
/// output gets its own name, and a destination taken after planning wins.
#[test]
fn planned_names_are_distinct_and_a_late_destination_wins() {
    let root = scratch("distinct-names").join("mod");
    let mesh = root.join("meshes/asset.nif");
    let sound = root.join("sound/asset.wav");
    write_file(&mesh, b"mesh bytes");
    write_file(&sound, b"sound bytes");
    // The Incompressible Archive is named `mod0.bsa`, which `mod.esp` does
    // not load, so it gets a plugin of its own.
    real_plugin(&root);
    write_file(&root.join("mod0.esp"), b"a real plugin");
    let log = Log::default();
    let sink = ProgressLog(log.clone());
    // The Standard Archive takes the Mod Root's name; the Incompressible one
    // needs another.
    let first_destination = root.join("mod.bsa");
    let competed = AtomicBool::new(false);
    let competitor = first_destination.clone();
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            merge_incompressible: false,
            merge_textures: false,
            ..ArchiveFinalizationChoices::default()
        },
        // A competing creator after planning, before the first attempt.
        probe: capacity(move |_| {
            if !competed.swap(true, Ordering::SeqCst) {
                write_file(&competitor, b"competing creator bytes");
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run_observed(std::slice::from_ref(&root), Some(&sink));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 2);
    assert!(result.safe_to_continue);
    assert!(!result.cancelled);
    assert_eq!(result.attempts[0].archive_path, first_destination);
    assert_ne!(result.attempts[1].archive_path, first_destination);
    assert!(!result.attempts[0].succeeded());
    assert_eq!(result.attempts[0].outcome.mutation(), MutationState::None);
    assert!(
        result.attempts[1].succeeded(),
        "{:?}",
        result.attempts[1].outcome
    );
    assert_eq!(
        result.attempts[1].outcome.mutation(),
        MutationState::Committed
    );
    assert_eq!(
        log.progress(),
        [
            "progress 0/2 ok=0 failed=0",
            "progress 1/2 ok=0 failed=1",
            "progress 2/2 ok=1 failed=1",
        ]
    );
    assert!(mesh.exists());
    assert!(!sound.exists());
    assert_eq!(
        std::fs::read(&first_destination).unwrap(),
        b"competing creator bytes"
    );
    assert!(reads_back(&result.attempts[1].archive_path));
    assert!(run.cleaned_up());
}

/// Origin: plannedPluginCollisionRetainsCommittedArchive. A competitor at
/// the planned Dummy Plugin name keeps the committed Archive and its sources,
/// and stops the run.
#[test]
fn a_competing_plugin_at_the_planned_name_keeps_archive_and_sources() {
    let root = scratch("planned-plugin-collision").join("mod");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    let planned_plugin = root.join("mod.esp");
    let competitor = planned_plugin.clone();
    let occupied = AtomicBool::new(false);
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        probe: capacity(move |_| {
            if !occupied.swap(true, Ordering::SeqCst) {
                write_file(&competitor, b"competing plugin bytes");
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    let attempt = &result.attempts[0];
    assert_eq!(
        attempt.outcome.failure_category(),
        Some(ArchiveFinalizationFailure::PluginCreationFailed)
    );
    assert_eq!(attempt.outcome.mutation(), MutationState::Committed);
    assert!(!attempt.safe_to_continue());
    assert!(!result.safe_to_continue);
    assert!(result.mutations.is_empty());
    assert!(reads_back(&attempt.archive_path));
    assert!(source.exists());
    assert_eq!(
        std::fs::read(&planned_plugin).unwrap(),
        b"competing plugin bytes"
    );
    assert!(run.cleaned_up());
}

/// Rust-only, for #602: the phase loop starts the next output only on an
/// attempt's safe-to-continue verdict. A competitor at the first Mod Root's
/// planned Dummy Plugin name leaves its committed output attempt an unsafe
/// Operation Failure, so the later Mod Root's output is never attempted and
/// the run is Failed, with the failure's detail in the run's evidence.
#[test]
fn an_unsafe_committed_output_attempt_stops_later_outputs_and_fails_the_run() {
    let parent = scratch("unsafe-committed-stops");
    let root = parent.join("mod-a");
    let later_root = parent.join("mod-b");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    let later_source = later_root.join("textures/later.dds");
    write_file(&later_source, b"later source bytes");
    let competitor = root_plugin(&root);
    let occupied = AtomicBool::new(false);
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        // The first capacity sample comes after planning froze mod-a's
        // planned Dummy Plugin name and before any output attempt.
        probe: capacity(move |_| {
            if !occupied.swap(true, Ordering::SeqCst) {
                write_file(&competitor, b"competing plugin bytes");
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(&[root.clone(), later_root.clone()]);

    assert_eq!(run.result.outcome(), RunOutcome::Failed);
    let result = run.finalization();
    assert_eq!(run.progress().unwrap().total(), 2);
    let [attempt] = result.attempts.as_slice() else {
        panic!("only the first output is attempted: {result:?}");
    };
    assert!(!attempt.succeeded());
    assert!(!attempt.safe_to_continue());
    assert_eq!(attempt.outcome.mutation(), MutationState::Committed);
    let failure = attempt.outcome.failure().expect("an Operation Failure");
    assert_eq!(
        failure.category(),
        ArchiveFinalizationFailure::PluginCreationFailed
    );
    assert!(!failure.detail().is_empty());
    assert!(!result.safe_to_continue);
    assert!(reads_back(&attempt.archive_path));
    assert!(source.exists());
    assert!(later_source.exists());
    assert!(archives_in(&later_root).is_empty());
    assert!(run.cleaned_up());
}

/// Sets `path`'s modification time a day back and returns it, so a later
/// rewrite would show.
fn age(path: &Path) -> SystemTime {
    let earlier = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(earlier)
        .unwrap();
    std::fs::metadata(path).unwrap().modified().unwrap()
}

/// Origin: plannedExactDummyIsReused. An exact Dummy Plugin that appears at
/// the planned name after planning is reused, not replaced.
#[test]
fn an_exact_dummy_at_the_planned_name_is_reused() {
    let root = scratch("planned-dummy-reused").join("mod");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    let planned_plugin = root.join("mod.esp");
    let written: Arc<Mutex<Option<SystemTime>>> = Arc::default();
    let (recorded, plugin) = (Arc::clone(&written), planned_plugin.clone());
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        probe: capacity(move |_| {
            let mut recorded = recorded.lock().unwrap();
            if recorded.is_none() {
                write_file(&plugin, sse_dummy_plugin());
                *recorded = Some(age(&plugin));
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let original = written.lock().unwrap().expect("the dummy appeared");
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(
        result.attempts[0].succeeded(),
        "{:?}",
        result.attempts[0].outcome
    );
    assert_eq!(
        result.attempts[0].outcome.mutation(),
        MutationState::Committed
    );
    assert!(reads_back(&result.attempts[0].archive_path));
    assert!(!source.exists());
    assert_eq!(
        std::fs::metadata(&planned_plugin)
            .unwrap()
            .modified()
            .unwrap(),
        original
    );
    assert_eq!(std::fs::read(&planned_plugin).unwrap(), sse_dummy_plugin());
    assert!(
        result
            .mutations
            .iter()
            .all(|mutation| mutation.kind != ArchiveFinalizationMutationKind::PluginCreation)
    );
    assert!(run.cleaned_up());
}

/// Origin: plannedOutputsRecordSharedDummyPublication. Two outputs share one
/// Dummy Plugin, published once as an effect of its own.
#[test]
fn outputs_sharing_a_dummy_plugin_publish_it_once() {
    let root = scratch("shared-dummy").join("mod");
    write_file(&root.join("meshes/asset.nif"), b"mesh bytes");
    write_file(&root.join("textures/asset.dds"), b"texture bytes");
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            delete_sources: false,
            merge_textures: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.attempts.len(), 2);
    for attempt in &result.attempts {
        assert!(attempt.succeeded(), "{:?}", attempt.outcome);
        assert_eq!(attempt.outcome.mutation(), MutationState::Committed);
    }
    assert_eq!(result.mutations.len(), 1);
    let mutation = &result.mutations[0];
    assert_eq!(mutation.mod_root, root);
    assert_eq!(mutation.path, root.join("mod.esp"));
    assert_eq!(
        mutation.kind,
        ArchiveFinalizationMutationKind::PluginCreation
    );
    assert_eq!(mutation.mutation, MutationState::Committed);
    assert_eq!(std::fs::read(&mutation.path).unwrap(), sse_dummy_plugin());
    assert!(run.cleaned_up());

    // The run's whole Run Evidence also summarizes its other phases' effects.
    let summaries = run.finalization_summaries();
    assert_eq!(summaries.len(), 1);
    let summary = summaries[0];
    assert_eq!(summary.mod_root, root);
    assert_eq!(summary.kind, MutationKind::ArchiveFinalization);
    assert_eq!((summary.committed, summary.partial_or_unknown), (3, 0));
}

/// Origin: plannedLoadingPluginDisappearsBeforeCommit. A Loading Plugin seen
/// while planning that disappears before the attempt is replaced by the
/// fallback Dummy Plugin.
#[test]
fn a_vanished_loading_plugin_gets_its_fallback() {
    let root = scratch("vanished-plugin").join("mod");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    let earlier_plugin = root.join("mod.esm");
    write_file(&earlier_plugin, b"existing loading plugin");
    let removed = Arc::new(AtomicBool::new(false));
    let (flag, vanishing) = (Arc::clone(&removed), earlier_plugin.clone());
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        probe: capacity(move |_| {
            if !flag.load(Ordering::SeqCst) {
                flag.store(std::fs::remove_file(&vanishing).is_ok(), Ordering::SeqCst);
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    assert!(removed.load(Ordering::SeqCst));
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(
        result.attempts[0].succeeded(),
        "{:?}",
        result.attempts[0].outcome
    );
    assert_eq!(
        result.attempts[0].outcome.mutation(),
        MutationState::Committed
    );
    assert!(!source.exists());
    let creations: Vec<_> = result
        .mutations
        .iter()
        .filter(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation)
        .collect();
    assert_eq!(creations.len(), 1);
    assert_eq!(creations[0].mod_root, root);
    assert_eq!(creations[0].path, root.join("mod.esp"));
    assert_eq!(creations[0].mutation, MutationState::Committed);
    assert!(run.cleaned_up());
}

/// The names an SSE-like game recognizes as loading `mod - Textures.bsa`:
/// either stem with any plugin extension.
fn recognized_texture_plugins(root: &Path) -> Vec<PathBuf> {
    [".esl", ".esm", ".esp"]
        .into_iter()
        .flat_map(|extension| {
            [
                root.join(format!("mod - Textures{extension}")),
                root.join(format!("mod{extension}")),
            ]
        })
        .collect()
}

/// Origin: linkedLoadingPluginRemainsUsable (both rows). A linked Loading
/// Plugin cannot justify deleting sources, since retargeting it could unload
/// the Archive, so an ordinary fallback is published at a recognized name.
#[test]
fn a_linked_loading_plugin_gets_an_ordinary_fallback() {
    for linked_name in ["mod.esm", "mod.esp"] {
        let parent = scratch(&format!("linked-plugin-{linked_name}"));
        let root = parent.join("mod");
        let source = root.join("textures/asset.dds");
        write_file(&source, b"source bytes");
        let target = parent.join("real-plugin.bin");
        write_file(&target, b"real loading plugin bytes");
        let link = root.join(linked_name);
        if !symlink(&target, &link) {
            eprintln!("skipped: file symlinks are unavailable on this host");
            return;
        }
        let finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                compress: false,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let run = finalizer.run(std::slice::from_ref(&root));

        let result = run.finalization();
        assert_eq!(result.attempts.len(), 1);
        assert!(
            result.attempts[0].succeeded(),
            "{:?}",
            result.attempts[0].outcome
        );
        assert!(reads_back(&result.attempts[0].archive_path));
        assert!(!source.exists());
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        let recognized = recognized_texture_plugins(&root);
        let fallbacks: Vec<_> = result
            .mutations
            .iter()
            .filter(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation)
            .map(|mutation| mutation.path.clone())
            .collect();
        assert_eq!(fallbacks.len(), 1, "{linked_name}");
        let fallback = &fallbacks[0];
        assert_ne!(*fallback, link);
        assert!(recognized.contains(fallback), "{}", fallback.display());
        let metadata = std::fs::symlink_metadata(fallback).unwrap();
        assert!(metadata.is_file() && !metadata.is_symlink());
        assert!(run.cleaned_up());
        std::fs::remove_file(&link).unwrap();
        assert!(fallback.exists());
    }
}

/// Origin: linkedLoadingPluginsWithoutFallbackRetainSources. With every
/// recognized name taken by a link, sources stay and the output fails.
#[test]
fn links_at_every_plugin_name_keep_the_sources() {
    let parent = scratch("linked-plugins-everywhere");
    let root = parent.join("mod");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    let target = parent.join("real-plugin.bin");
    write_file(&target, b"linked loading plugin");
    let probe = parent.join("symlink-probe");
    if !symlink(&target, &probe) {
        eprintln!("skipped: file symlinks are unavailable on this host");
        return;
    }
    std::fs::remove_file(&probe).unwrap();
    let recognized = recognized_texture_plugins(&root);
    let linked = Arc::new(AtomicBool::new(false));
    let (flag, names, link_target) = (Arc::clone(&linked), recognized.clone(), target.clone());
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        // After planning, links occupy every recognized Loading Plugin name.
        probe: capacity(move |_| {
            if !flag.swap(true, Ordering::SeqCst) {
                for name in &names {
                    assert!(symlink(&link_target, name));
                }
            }
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    assert!(linked.load(Ordering::SeqCst));
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert_eq!(
        result.attempts[0].outcome.failure_category(),
        Some(ArchiveFinalizationFailure::PluginCreationFailed)
    );
    assert!(source.exists());
    assert!(reads_back(&result.attempts[0].archive_path));
    assert!(run.cleaned_up());
    for name in &recognized {
        std::fs::remove_file(name).unwrap();
    }
}

/// Origin: loadingPluginRemainsPinnedThroughSourceCleanup (both rows). The
/// Loading Plugin, found or published, cannot be deleted until every packed
/// source is gone.
#[test]
fn the_loading_plugin_stays_pinned_through_source_cleanup() {
    for published in [false, true] {
        let root = scratch(&format!("pinned-plugin-{published}")).join("mod");
        // A long cleanup makes the interval after plugin selection observable.
        let mut sources: Vec<PathBuf> = (0..1024)
            .map(|index| root.join(format!("textures/asset-{index}.dds")))
            .collect();
        for source in &sources {
            write_file(source, b"source bytes");
        }
        sources.sort();
        let plugin = root.join(if published { "mod.esp" } else { "mod.esm" });
        if !published {
            write_file(&plugin, b"existing loading plugin");
        }
        let finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                compress: false,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let stop = AtomicBool::new(false);
        let (run, (saw_cleanup_gap, removed_plugin)) = std::thread::scope(|scope| {
            let remover = scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    // Cleanup is in progress once exactly one end of the
                    // ordered source set is gone.
                    let (first, last) = (
                        sources[0].try_exists(),
                        sources[sources.len() - 1].try_exists(),
                    );
                    if let (Ok(first), Ok(last)) = (first, last)
                        && first != last
                    {
                        return (true, std::fs::remove_file(&plugin).is_ok());
                    }
                    std::thread::yield_now();
                }
                (false, false)
            });
            let run = finalizer.run(std::slice::from_ref(&root));
            stop.store(true, Ordering::SeqCst);
            (run, remover.join().unwrap())
        });

        let result = run.finalization();
        assert_eq!(result.attempts.len(), 1);
        assert!(
            result.attempts[0].succeeded(),
            "{:?}",
            result.attempts[0].outcome
        );
        assert!(
            saw_cleanup_gap,
            "source cleanup was never observed in progress"
        );
        assert!(!removed_plugin);
        assert!(reads_back(&result.attempts[0].archive_path));
        assert!(sources.iter().all(|source| !source.exists()));
        assert!(plugin.is_file());
        std::fs::remove_file(&plugin).unwrap();
        assert!(run.cleaned_up());
    }
}

/// Origin: committedArchiveRetainsLockedSource (both rows). After a commit,
/// a source that cannot be deleted lets later outputs go on only while it is
/// still readable recovery material.
#[test]
fn a_locked_source_after_commit_continues_only_while_readable() {
    for deny_reads in [false, true] {
        let parent = scratch(&format!("locked-source-{deny_reads}"));
        let root = parent.join("mod-a");
        let later_root = parent.join("mod-b");
        let source = root.join("textures/asset.dds");
        write_file(&source, b"retained source bytes");
        let later_source = later_root.join("textures/later.dds");
        write_file(&later_source, b"later source bytes");
        real_plugin(&root);
        real_plugin(&later_root);
        let empty_directory = root.join("empty/nested");
        std::fs::create_dir_all(&empty_directory).unwrap();
        // Permit packing and verification reads, but deny deletion.
        let locked = Arc::new(hold(&source, SHARE_READ));
        let mut finalizer = Finalizer {
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: false,
                compress: false,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        if deny_reads {
            // A whole-file byte-range lock, taken once the writer has read
            // the source, makes every other handle's reads fail: the file
            // exists but is no longer usable recovery material.
            let lock = Arc::clone(&locked);
            let taken = AtomicBool::new(false);
            finalizer.writer.after_write = Some(Box::new(move |_| {
                if !taken.swap(true, Ordering::SeqCst) {
                    lock.try_lock().unwrap();
                }
            }));
        }
        let mut run = finalizer.run(&[root.clone(), later_root.clone()]);
        run.release_fakes();
        drop(locked);

        let result = run.finalization();
        assert_eq!(result.attempts.len(), if deny_reads { 1 } else { 2 });
        let first = &result.attempts[0];
        assert!(!first.succeeded());
        assert_eq!(
            first.outcome.failure_category(),
            Some(ArchiveFinalizationFailure::SourceCleanupFailed)
        );
        assert_eq!(first.outcome.mutation(), MutationState::Committed);
        assert_eq!(result.safe_to_continue, !deny_reads);
        assert!(reads_back(&first.archive_path));
        assert_eq!(later_source.exists(), deny_reads);
        assert_eq!(archives_in(&later_root).len(), usize::from(!deny_reads));
        assert_eq!(empty_directory.exists(), deny_reads);
        if !deny_reads {
            let last = result.attempts.last().unwrap();
            assert!(last.succeeded(), "{:?}", last.outcome);
            assert!(reads_back(&last.archive_path));
        }
        assert_eq!(std::fs::read(&source).unwrap(), b"retained source bytes");
        assert!(run.cleaned_up());
    }
}

/// Origin: packingRequiresArchiveCreationRequest. Without an Archive creation
/// request nothing is packed and no Loading Plugin is touched, but empty
/// directories are still pruned.
#[test]
fn without_archive_creation_only_pruning_runs() {
    let root = scratch("no-archive-creation").join("mod");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    write_file(&root.join("existing.bsa"), b"retained archive");
    std::fs::create_dir_all(root.join("empty/nested")).unwrap();
    let probes = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&probes);
    let finalizer = Finalizer {
        no_archive_creation: true,
        probe: capacity(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Some(UNLIMITED)
        }),
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert!(result.attempts.is_empty());
    assert_eq!(result.failure, None);
    assert!(result.safe_to_continue);
    assert_eq!(run.progress().unwrap().total(), 0);
    // Neither packing nor plugin maintenance for the existing Archive ran.
    assert_eq!(probes.load(Ordering::SeqCst), 0);
    assert!(source.exists());
    assert_eq!(archives_in(&root), [root.join("existing.bsa")]);
    assert!(!root.join("existing.esp").exists());
    assert!(!root.join(".cao-staging").exists());
    assert!(!root.join("empty").exists());
    assert_eq!(result.mutations.len(), 1);
    assert_eq!(
        result.mutations[0].kind,
        ArchiveFinalizationMutationKind::EmptyDirectoryPruning
    );
    assert_eq!(result.mutations[0].mutation, MutationState::Committed);
    assert_eq!(result.mutations[0].count, 2);
    assert!(run.cleaned_up());
}

/// **Deviation 20 (pruning).** An empty directory is pruned even when its
/// path contains "separator": C++ skipped any such directory, so a mods
/// folder below a mod-manager separator was never pruned at all.
#[test]
fn deviation_20_pruning_has_no_separator_rule() {
    let root = scratch("deviation-20").join("Separator mods").join("mod");
    std::fs::create_dir_all(root.join("separator/empty")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    let finalizer = Finalizer {
        no_archive_creation: true,
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert!(std::fs::read_dir(&root).unwrap().next().is_none());
    assert_eq!(result.mutations.len(), 1);
    assert_eq!(result.mutations[0].count, 3);
    assert!(run.cleaned_up());
}

/// Split points: sources over the Archive Limit split into several Archives of
/// one kind, in sorted order. The first takes the plugin-derived name, the
/// rest the next free counter names, and each gets its own Loading Plugin.
/// A test cannot cheaply reach a real game's 2 GiB Archive Limit, so this pins
/// the finalization side; `cao-archive-rules` pins the exact split boundaries.
#[test]
fn split_outputs_take_counter_names_and_their_own_plugins() {
    let root = scratch("split-points").join("mod");
    for name in ["c", "a", "b"] {
        write_file(&root.join(format!("meshes/{name}.nif")), b"twelve bytes");
    }
    let mut finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    // Room for one source per Archive.
    finalizer.archive_rules = ArchiveRules::for_test(Game::Sse, 20, None);
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    let archives: Vec<_> = result
        .attempts
        .iter()
        .map(|attempt| {
            assert!(attempt.succeeded(), "{:?}", attempt.outcome);
            attempt.archive_path.clone()
        })
        .collect();
    assert_eq!(
        archives,
        [
            root.join("mod.bsa"),
            root.join("mod0.bsa"),
            root.join("mod1.bsa")
        ]
    );
    let names: Vec<_> = run
        .toolset
        .writer
        .writes()
        .into_iter()
        .map(|write| write.names)
        .collect();
    assert_eq!(
        names,
        [["meshes/a.nif"], ["meshes/b.nif"], ["meshes/c.nif"]]
    );
    for plugin in ["mod.esp", "mod0.esp", "mod1.esp"] {
        assert_eq!(
            std::fs::read(root.join(plugin)).unwrap(),
            sse_dummy_plugin()
        );
    }
    assert!(!root.join("meshes").exists());
    assert!(run.cleaned_up());
}

/// The size limit only groups sources: a source larger than it is packed into
/// an Archive of its own rather than failing, and the sources around it still
/// split at the limit.
#[test]
fn a_source_over_the_size_limit_is_packed_into_an_archive_of_its_own() {
    let root = scratch("split-oversize").join("mod");
    write_file(&root.join("meshes/a.nif"), b"five!");
    write_file(&root.join("meshes/b.nif"), &[b'b'; 30]);
    write_file(&root.join("meshes/c.nif"), b"five!");
    let mut finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    // Room for both small sources, but not for the 30-byte one.
    finalizer.archive_rules = ArchiveRules::for_test(Game::Sse, 20, None);
    let run = finalizer.run(std::slice::from_ref(&root));

    let result = run.finalization();
    assert_eq!(result.failure, None);
    let archives: Vec<_> = result
        .attempts
        .iter()
        .map(|attempt| {
            assert!(attempt.succeeded(), "{:?}", attempt.outcome);
            attempt.archive_path.clone()
        })
        .collect();
    assert_eq!(
        archives,
        [
            root.join("mod.bsa"),
            root.join("mod0.bsa"),
            root.join("mod1.bsa")
        ]
    );
    let names: Vec<_> = run
        .toolset
        .writer
        .writes()
        .into_iter()
        .map(|write| write.names)
        .collect();
    // Sorted order: `a` opens the first Archive, `b` cannot join it and gets
    // its own, and `c` cannot join `b`'s, which is already past the limit.
    assert_eq!(
        names,
        [["meshes/a.nif"], ["meshes/b.nif"], ["meshes/c.nif"]]
    );
    assert!(!root.join("meshes").exists());
    assert!(run.cleaned_up());
}

/// A game whose Textures container differs from its Main container (FO4) never
/// merges Textures into the Main Archive, even when asked; a game that allows
/// it (SSE) merges them.
#[test]
fn deviation_21_separate_texture_games_never_merge_textures() {
    for separate in [true, false] {
        let root = scratch(&format!("deviation-21-{separate}")).join("mod");
        write_file(&root.join("meshes/asset.nif"), b"mesh bytes");
        write_file(&root.join("textures/asset.dds"), b"texture bytes");
        real_plugin(&root);
        let finalizer = Finalizer {
            archive_rules: ArchiveRules::for_profile(
                if separate { Game::Fo4 } else { Game::Sse },
                None,
            ),
            // Incompressible merging is not under test here.
            settings: ArchiveFinalizationChoices {
                create_dummy_plugins: false,
                merge_incompressible: false,
                merge_textures: true,
                ..ArchiveFinalizationChoices::default()
            },
            ..Finalizer::default()
        };
        let run = finalizer.run(std::slice::from_ref(&root));

        let result = run.finalization();
        assert!(result.attempts.iter().all(|attempt| attempt.succeeded()));
        let kinds: Vec<_> = run
            .toolset
            .writer
            .writes()
            .into_iter()
            .map(|write| (write.kind, write.names))
            .collect();
        if separate {
            assert_eq!(
                kinds,
                [
                    (ArchiveType::Standard, vec!["meshes/asset.nif".to_owned()]),
                    (ArchiveType::Textures, vec!["textures/asset.dds".to_owned()]),
                ]
            );
            assert_eq!(
                archives_in(&root),
                [root.join("mod - Main.ba2"), root.join("mod - Textures.ba2")]
            );
        } else {
            assert_eq!(
                kinds,
                [(
                    ArchiveType::Standard,
                    vec![
                        "meshes/asset.nif".to_owned(),
                        "textures/asset.dds".to_owned()
                    ]
                )]
            );
        }
        assert!(run.cleaned_up());
    }
}

/// Archive Finalization is the only layer that contains a panic inside an
/// output attempt. A writer panicking once it has written the first Archive
/// to staging becomes that attempt's Unexpected Exception, which forbids
/// continuation: nothing is published, the later Mod Root's output is never
/// attempted, and pruning does not run.
#[test]
fn a_writer_panicking_after_its_write_is_an_unexpected_exception_that_stops_later_outputs() {
    let parent = scratch("writer-panics");
    let root = parent.join("mod-a");
    let later_root = parent.join("mod-b");
    let source = root.join("textures/asset.dds");
    write_file(&source, b"source bytes");
    let later_source = later_root.join("textures/later.dds");
    write_file(&later_source, b"later source bytes");
    real_plugin(&root);
    real_plugin(&later_root);
    let empty_directory = root.join("empty/nested");
    std::fs::create_dir_all(&empty_directory).unwrap();
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        writer: FakeArchiveWriter::panicking_after_write(),
        ..Finalizer::default()
    };
    let run = finalizer.run(&[root.clone(), later_root.clone()]);

    let result = run.finalization();
    assert_eq!(run.progress().unwrap().total(), 2);
    assert_eq!(
        result.attempts.len(),
        1,
        "the later output is not attempted"
    );
    let attempt = &result.attempts[0];
    assert_eq!(
        attempt.outcome.failure_category(),
        Some(ArchiveFinalizationFailure::UnexpectedException)
    );
    assert_eq!(
        attempt.outcome.failure().map(|failure| failure.detail()),
        Some("the archive writer panicked")
    );
    assert!(!attempt.safe_to_continue());
    assert_eq!(attempt.outcome.mutation(), MutationState::None);
    assert!(!result.safe_to_continue);
    assert_eq!(run.toolset.writer.writes().len(), 1);
    assert!(source.exists());
    assert!(later_source.exists());
    assert!(archives_in(&root).is_empty());
    assert!(archives_in(&later_root).is_empty());
    assert!(empty_directory.exists(), "pruning does not run");
    assert!(run.cleaned_up());
}

/// Archive Finalization hands `ArchiveWriter::write` the planned logical
/// output Archive path (never an internal `.cao-staging` path) and flushes
/// small buffered writes before publishing the Archive.
#[test]
fn finalization_passes_the_planned_archive_path_and_flushes_buffered_output() {
    let root = scratch("planned-archive-path").join("mod");
    write_file(&root.join("meshes/asset.nif"), b"tiny");
    real_plugin(&root);
    let finalizer = Finalizer {
        settings: ArchiveFinalizationChoices {
            create_dummy_plugins: false,
            compress: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    };
    let run = finalizer.run(std::slice::from_ref(&root));

    let expected = root.join("mod.bsa");
    let result = run.finalization();
    assert_eq!(result.attempts.len(), 1);
    assert!(result.attempts[0].succeeded(), "{:?}", result.attempts[0]);
    let writes = run.toolset.writer.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].archive_path, expected);
    assert!(
        !writes[0]
            .archive_path
            .to_string_lossy()
            .contains(".cao-staging"),
        "{:?}",
        writes[0].archive_path
    );
    let entries = FakeArchiveReader::default()
        .list_entries(&expected)
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "meshes/asset.nif");
    assert_eq!(entries[0].decompressed_size, 4);
    assert!(run.cleaned_up());
}

/// When `ArchiveWriter::write` writes partial buffered bytes and then stops
/// with `Error::Cancelled`, an error, or a panic, `write_buffered` skips
/// flushing and closes the exclusive staged handle before abandonment or
/// Safety Cleanup so no sharing violation occurs; on `Error::Cancelled`,
/// `receipt.abandon()` deletes the staged file before Safety Cleanup begins.
#[test]
fn finalization_releases_staged_handle_on_writer_cancel_error_and_panic() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Cancelled,
        Error,
        Panic,
    }

    fn staged_archive_files(root: &Path) -> Vec<PathBuf> {
        let staging = root.join(".cao-staging");
        let Ok(entries) = std::fs::read_dir(&staging) else {
            return Vec::new();
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                for child in std::fs::read_dir(&path).unwrap() {
                    files.push(child.unwrap().path());
                }
            }
        }
        files.sort();
        files
    }

    struct PartialWriter {
        mode: Mode,
        seen_paths: Arc<Mutex<Vec<PathBuf>>>,
        staged_during_write: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl ArchiveWriter for PartialWriter {
        fn write(
            &self,
            _: &ArchiveData,
            _: bool,
            root: &Path,
            archive_path: &Path,
            out: &mut dyn Write,
            _: &(dyn Fn() -> bool + Sync),
        ) -> Result<(), Error> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(archive_path.to_path_buf());
            *self.staged_during_write.lock().unwrap() = staged_archive_files(root);
            out.write_all(b"partial buffered archive").unwrap();
            match self.mode {
                Mode::Cancelled => Err(Error::Cancelled),
                Mode::Error => Err(Error::Archive("simulated archive write failure".to_owned())),
                Mode::Panic => panic!("simulated archive writer panic"),
            }
        }
    }

    type StagedSnapshot = Vec<(PathBuf, Vec<u8>)>;

    struct PreCleanupObserver {
        root: PathBuf,
        staged_before_cleanup: Arc<Mutex<Option<StagedSnapshot>>>,
    }

    impl RunObservationSink for PreCleanupObserver {
        fn record_phase(&self, phase: &RunPhaseRecord) {
            if phase.phase() == RunPhase::SafetyCleanup {
                // `RunExecutor` records Safety Cleanup immediately before
                // running `artifacts.cleanup()`, so observing here proves what
                // remained on disk prior to Safety Cleanup.
                let snapshot = staged_archive_files(&self.root)
                    .into_iter()
                    .map(|path| {
                        let bytes = std::fs::read(&path).expect(
                            "exclusive staged handle must already be closed before Safety Cleanup",
                        );
                        (path, bytes)
                    })
                    .collect();
                *self.staged_before_cleanup.lock().unwrap() = Some(snapshot);
            }
        }

        fn record_failure(&self, _: &RunFailure) {}

        fn record_diagnostic(&self, _: &RunDiagnostic) {}
    }

    for (label, mode) in [
        ("cancelled", Mode::Cancelled),
        ("error", Mode::Error),
        ("panic", Mode::Panic),
    ] {
        let root = scratch(&format!("writer-release-{label}")).join("mod");
        write_file(&root.join("meshes/asset.nif"), b"mesh payload");
        real_plugin(&root);
        let seen_paths = Arc::new(Mutex::new(Vec::new()));
        let seen_for_seam = Arc::clone(&seen_paths);
        let staged_during_write = Arc::new(Mutex::new(Vec::new()));
        let staged_for_seam = Arc::clone(&staged_during_write);
        let staged_before_cleanup = Arc::new(Mutex::new(None));
        let observer = PreCleanupObserver {
            root: root.clone(),
            staged_before_cleanup: Arc::clone(&staged_before_cleanup),
        };

        let request =
            ArchiveRunRequest::new(&root).with_archive_finalization(ArchiveFinalizationChoices {
                create_dummy_plugins: false,
                compress: false,
                ..ArchiveFinalizationChoices::default()
            });
        let configuration = request.seams_configuration(Box::new(move || ArchiveSeams {
            reader: Arc::new(FakeArchiveReader::default()),
            volume_probe: Arc::new(FakeVolumeProbe::default()),
            writer: Arc::new(PartialWriter {
                mode,
                seen_paths: Arc::clone(&seen_for_seam),
                staged_during_write: Arc::clone(&staged_for_seam),
            }),
        }));
        let result = request.execute(&configuration, Some(&observer), &CancellationToken::new());

        let during_write = staged_during_write.lock().unwrap().clone();
        assert_eq!(
            during_write.len(),
            1,
            "{label}: expected one staged archive file during write, got {during_write:?}"
        );
        let before_cleanup = staged_before_cleanup
            .lock()
            .unwrap()
            .clone()
            .expect("Safety Cleanup phase was observed");
        match mode {
            Mode::Cancelled => {
                assert!(
                    before_cleanup.is_empty(),
                    "{label}: receipt.abandon() must delete staged file before Safety Cleanup, found {before_cleanup:?}"
                );
            }
            Mode::Error | Mode::Panic => {
                assert_eq!(
                    before_cleanup,
                    vec![(during_write[0].clone(), Vec::new())],
                    "{label}: expected unflushed, closed staged file left for Safety Cleanup"
                );
            }
        }
        assert!(
            staged_archive_files(&root).is_empty(),
            "{label}: staged archive files remained after Safety Cleanup"
        );
        assert!(
            result.cleanup_failures().is_empty(),
            "{label}: {:?}",
            result.cleanup_failures()
        );
        assert_eq!(
            *seen_paths.lock().unwrap(),
            [root.join("mod.bsa")],
            "{label}"
        );
        assert!(archives_in(&root).is_empty(), "{label}");
        assert!(root.join("meshes/asset.nif").exists(), "{label}");

        let finalization = result.archive_finalization().unwrap();
        match mode {
            Mode::Cancelled => {
                assert!(finalization.attempts.is_empty(), "{label}");
            }
            Mode::Error => {
                assert_eq!(finalization.attempts.len(), 1, "{label}");
                assert_eq!(
                    finalization.attempts[0].outcome.failure_category(),
                    Some(ArchiveFinalizationFailure::WriteFailed),
                    "{label}"
                );
                assert!(
                    finalization.attempts[0]
                        .outcome
                        .failure()
                        .unwrap()
                        .detail()
                        .contains("simulated archive write failure"),
                    "{label}"
                );
            }
            Mode::Panic => {
                assert_eq!(finalization.attempts.len(), 1, "{label}");
                assert_eq!(
                    finalization.attempts[0].outcome.failure_category(),
                    Some(ArchiveFinalizationFailure::UnexpectedException),
                    "{label}"
                );
                assert!(
                    finalization.attempts[0]
                        .outcome
                        .failure()
                        .unwrap()
                        .detail()
                        .contains("simulated archive writer panic"),
                    "{label}"
                );
            }
        }
    }
}

/// Removes tracked files/junctions on drop so unpaired-surrogate entries and
/// junction loops never remain in scratch directories after a test.
struct PathCleanup(Vec<PathBuf>);

impl PathCleanup {
    fn new() -> Self {
        Self(Vec::new())
    }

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

/// Stray non-Unicode filenames (unpaired UTF-16 surrogates) in a Mod Root are
/// skipped during both planning and post-output Loading Plugin maintenance.
#[test]
fn non_unicode_filename_in_mod_root_is_skipped_by_planning_and_maintenance() {
    let root = scratch("non-unicode-mod-root").join("mod");
    let mut cleanup = PathCleanup::new();
    write_file(&root.join("meshes/asset.nif"), b"mesh bytes");
    write_file(&root.join("existing.bsa"), b"existing archive");

    let stray = cleanup.track(root.join(OsString::from_wide(&[b'x' as u16, 0xD800])));
    let bad_plugin = cleanup.track(root.join(OsString::from_wide(&[
        b'p' as u16,
        0xD800,
        b'.' as u16,
        b'e' as u16,
        b's' as u16,
        b'p' as u16,
    ])));
    std::fs::write(&stray, b"unrelated non-unicode file").unwrap();
    std::fs::write(&bad_plugin, b"non-unicode plugin name").unwrap();

    let run = Finalizer::default().run(std::slice::from_ref(&root));

    assert_eq!(
        run.result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        run.result.failures()
    );
    let finalization = run.finalization();
    assert_eq!(finalization.failure, None);
    assert!(finalization.safe_to_continue);
    assert_eq!(finalization.attempts.len(), 1);
    assert!(
        finalization.attempts[0].succeeded(),
        "{:?}",
        finalization.attempts[0].outcome
    );
    assert_eq!(finalization.attempts[0].archive_path, root.join("mod.bsa"));

    let created_plugins: Vec<_> = finalization
        .mutations
        .iter()
        .filter(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation)
        .map(|mutation| mutation.path.clone())
        .collect();
    assert!(
        created_plugins.contains(&root.join("mod.esp")),
        "{created_plugins:?}"
    );
    assert!(
        created_plugins.contains(&root.join("existing.esp")),
        "{created_plugins:?}"
    );
    assert_eq!(
        std::fs::read(root.join("existing.esp")).unwrap(),
        sse_dummy_plugin()
    );
    assert!(run.cleaned_up());
}

/// Directory junctions named like a plugin or Archive are ignored across
/// output naming, existing-Archive Loading Plugin maintenance, and
/// `CaseTwinNames` diagnostics.
#[test]
fn directory_junctions_named_like_plugins_or_archives_are_ignored() {
    let parent = scratch("junction-plugin-archive-names");
    let root = parent.join("mod");
    let target = parent.join("real-dir");
    let mut cleanup = PathCleanup::new();
    std::fs::create_dir_all(&target).unwrap();
    write_file(&root.join("meshes/asset.nif"), b"mesh bytes");
    junction(&cleanup.track(root.join("Folder.esp")), &target);
    junction(&cleanup.track(root.join("Folder.bsa")), &target);

    let run = Finalizer::default().run(std::slice::from_ref(&root));

    assert_eq!(
        run.result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        run.result.failures()
    );
    let finalization = run.finalization();
    assert_eq!(finalization.failure, None);
    assert_eq!(finalization.attempts.len(), 1);
    assert!(
        finalization.attempts[0].succeeded(),
        "{:?}",
        finalization.attempts[0].outcome
    );
    // Output falls back to Mod Root name rather than the junction `Folder.esp`.
    assert_eq!(finalization.attempts[0].archive_path, root.join("mod.bsa"));
    // Only `mod.esp` is created; junction `Folder.bsa` gets no Dummy Plugin.
    let created_plugins: Vec<_> = finalization
        .mutations
        .iter()
        .filter(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation)
        .map(|mutation| mutation.path.clone())
        .collect();
    assert_eq!(created_plugins, [root.join("mod.esp")]);
    assert!(run.cleaned_up());

    // In a case-sensitive Mod Root, a junction sharing a name in different
    // case with a real plugin or Archive must not produce `CaseTwinNames`.
    if let Some(cs_root) = common::case_sensitive_dir("finalization-junction-case-twins") {
        write_file(&cs_root.join("meshes/asset.nif"), b"mesh bytes");
        write_file(&cs_root.join("Folder.esp"), b"a real plugin");
        write_file(&cs_root.join("Old.bsa"), b"an existing archive");
        junction(&cleanup.track(cs_root.join("folder.esp")), &target);
        junction(&cleanup.track(cs_root.join("old.bsa")), &target);

        let run = Finalizer::default().run(std::slice::from_ref(&cs_root));
        let warnings: Vec<_> = run
            .result
            .diagnostics()
            .iter()
            .filter(|diagnostic| diagnostic.code == RunDiagnosticCode::CaseTwinNames)
            .collect();
        assert!(warnings.is_empty(), "unexpected case twins: {warnings:?}");
        assert_eq!(run.result.outcome(), RunOutcome::Succeeded);
        assert!(run.cleaned_up());
    }
}

/// Leading-dot names (`.esp`, `.bsa`) are ignored across output naming,
/// existing-Archive Loading Plugin maintenance, and `CaseTwinNames`.
#[test]
fn leading_dot_plugin_and_archive_names_are_ignored_everywhere() {
    let root = scratch("leading-dot-names").join("mod");
    write_file(&root.join("meshes/asset.nif"), b"mesh bytes");
    write_file(&root.join(".esp"), b"not a plugin");
    write_file(&root.join(".bsa"), b"not an archive");

    let run = Finalizer::default().run(std::slice::from_ref(&root));

    assert_eq!(
        run.result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        run.result.failures()
    );
    let finalization = run.finalization();
    assert_eq!(finalization.failure, None);
    assert_eq!(finalization.attempts.len(), 1);
    assert!(
        finalization.attempts[0].succeeded(),
        "{:?}",
        finalization.attempts[0].outcome
    );
    assert_eq!(finalization.attempts[0].archive_path, root.join("mod.bsa"));
    let created_plugins: Vec<_> = finalization
        .mutations
        .iter()
        .filter(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation)
        .map(|mutation| mutation.path.clone())
        .collect();
    assert_eq!(created_plugins, [root.join("mod.esp")]);
    assert!(run.cleaned_up());

    if let Some(cs_root) = common::case_sensitive_dir("finalization-leading-dot-case-twins") {
        write_file(&cs_root.join("meshes/asset.nif"), b"mesh bytes");
        for name in [".esp", ".ESP", ".bsa", ".BSA"] {
            write_file(&cs_root.join(name), b"dot entry");
        }
        let run = Finalizer::default().run(std::slice::from_ref(&cs_root));
        let warnings: Vec<_> = run
            .result
            .diagnostics()
            .iter()
            .filter(|diagnostic| diagnostic.code == RunDiagnosticCode::CaseTwinNames)
            .collect();
        assert!(warnings.is_empty(), "unexpected case twins: {warnings:?}");
        assert_eq!(run.result.outcome(), RunOutcome::Succeeded);
        assert!(run.cleaned_up());
    }
}

/// An unresolvable reparse point whose name matches a plugin or Archive fails
/// only its own Mod Root during planning, while an unrelated looping link in a
/// sibling Mod Root is never stat'd and does not disrupt finalization.
#[test]
fn matching_unresolvable_link_fails_only_its_mod_root_while_unrelated_links_are_ignored() {
    let parent = scratch("matching-vs-unrelated-link-loop");
    let mods = parent.join("mods");
    let bad_root = mods.join("bad-mod");
    let good_root = mods.join("good-mod");
    let mut cleanup = PathCleanup::new();

    write_file(&bad_root.join("meshes/asset.nif"), b"bad mod mesh");
    write_file(&bad_root.join("A.esp"), b"real plugin");
    write_file(&good_root.join("meshes/asset.nif"), b"good mod mesh");

    // `Loop.bsa` matches Archive naming; planning must fail on its unresolvable
    // target instead of treating it as a regular Archive and publishing a
    // Dummy Plugin for it.
    let bad_link = cleanup.track(bad_root.join("Loop.bsa"));
    let bad_hop = cleanup.track(parent.join("bad-hop"));
    junction(&bad_link, &bad_hop);
    junction(&bad_hop, &bad_link);

    let unrelated_link = cleanup.track(good_root.join("UnrelatedLink"));
    let unrelated_hop = cleanup.track(parent.join("unrelated-hop"));
    junction(&unrelated_link, &unrelated_hop);
    junction(&unrelated_hop, &unrelated_link);

    let run = Finalizer::default().run(&[bad_root.clone(), good_root.clone()]);

    assert_eq!(run.result.outcome(), RunOutcome::CompletedWithFailures);
    let finalization = run.finalization();
    assert_eq!(
        finalization.failure_category(),
        Some(ArchiveFinalizationFailure::PlanningFailed)
    );
    assert!(finalization.safe_to_continue);
    let detail = finalization.failure.as_ref().unwrap().detail();
    assert!(detail.contains(&bad_link.display().to_string()), "{detail}");

    assert_eq!(finalization.attempts.len(), 1);
    assert_eq!(finalization.attempts[0].mod_root, good_root);
    assert!(
        finalization.attempts[0].succeeded(),
        "{:?}",
        finalization.attempts[0].outcome
    );
    assert!(bad_root.join("meshes/asset.nif").exists());
    assert!(!good_root.join("meshes/asset.nif").exists());
    assert!(run.cleaned_up());
}

/// File symlinks pointing to regular plugins or Archives remain recognized
/// during planning and existing-Archive maintenance, while dangling symlinks
/// are skipped rather than naming outputs or triggering Dummy Plugins.
#[test]
fn file_symlinks_are_recognized_and_dangling_symlinks_are_skipped() {
    let parent = scratch("file-and-dangling-symlinks");
    let root = parent.join("mod");
    let target_archive = parent.join("target-archive.bin");
    let target_plugin = parent.join("target-plugin.bin");
    let missing_target = parent.join("missing.bin");
    let mut cleanup = PathCleanup::new();

    write_file(&root.join("meshes/asset.nif"), b"mesh bytes");
    write_file(&target_archive, b"linked archive bytes");
    write_file(&target_plugin, b"linked real plugin bytes");

    let linked_archive = cleanup.track(root.join("Linked.bsa"));
    if !symlink(&target_archive, &linked_archive) {
        eprintln!("skipped: file symlinks are unavailable on this host");
        return;
    }
    let dangling_plugin = cleanup.track(root.join("Dangling.esp"));
    let dangling_archive = cleanup.track(root.join("Dangling.bsa"));
    assert!(symlink(&missing_target, &dangling_plugin));
    assert!(symlink(&missing_target, &dangling_archive));

    let run = Finalizer::default().run(std::slice::from_ref(&root));
    assert_eq!(
        run.result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        run.result.failures()
    );
    let finalization = run.finalization();
    assert_eq!(finalization.attempts.len(), 1);
    assert!(
        finalization.attempts[0].succeeded(),
        "{:?}",
        finalization.attempts[0].outcome
    );
    // Dangling `Dangling.esp` was skipped, so the output took the Mod Root name.
    assert_eq!(finalization.attempts[0].archive_path, root.join("mod.bsa"));

    let mut created_plugins: Vec<_> = finalization
        .mutations
        .iter()
        .filter(|mutation| mutation.kind == ArchiveFinalizationMutationKind::PluginCreation)
        .map(|mutation| mutation.path.clone())
        .collect();
    created_plugins.sort();
    // `Linked.bsa` received its Dummy Plugin; `Dangling.bsa` did not.
    assert_eq!(
        created_plugins,
        [root.join("Linked.esp"), root.join("mod.esp")]
    );
    assert!(run.cleaned_up());

    // A file symlink pointing to a real plugin names the output Archive and
    // satisfies `LoadingPluginStrength::Present` when sources are kept.
    let linked_root = parent.join("linked-plugin-mod");
    write_file(&linked_root.join("meshes/asset.nif"), b"mesh bytes");
    let linked_plugin = cleanup.track(linked_root.join("NamedByLink.esp"));
    assert!(symlink(&target_plugin, &linked_plugin));

    let run = Finalizer {
        settings: ArchiveFinalizationChoices {
            delete_sources: false,
            ..ArchiveFinalizationChoices::default()
        },
        ..Finalizer::default()
    }
    .run(std::slice::from_ref(&linked_root));
    assert_eq!(
        run.result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        run.result.failures()
    );
    let finalization = run.finalization();
    assert_eq!(finalization.attempts.len(), 1);
    assert!(
        finalization.attempts[0].succeeded(),
        "{:?}",
        finalization.attempts[0].outcome
    );
    assert_eq!(
        finalization.attempts[0].archive_path,
        linked_root.join("NamedByLink.bsa")
    );
    assert!(
        finalization.mutations.is_empty(),
        "{:?}",
        finalization.mutations
    );
    assert!(run.cleaned_up());
}
