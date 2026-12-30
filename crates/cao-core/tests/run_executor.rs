//! Run Executor scenarios: phase traversal, Preparing failures, Safety Cleanup,
//! and terminal classification at the synchronous seam beneath the service.
//!
//! Work runs through a [`ScriptedToolset`]: the executor runs every work phase
//! itself, Asset scenarios cross the real Asset execution seam via
//! [`ScriptedToolset::with_asset_hook`], and Archive extraction and Archive
//! Finalization run over the fake Archive reader, writer, and volume probe.
//! Phase-timed triggers observe phase records through a [`RecordingSink`], and
//! cancellation goes through the run's token.

mod common;

use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cao_core::Error;
use cao_core::execution::{
    AssetBackendError, AssetExecutionFailure, ExecutionTarget, LoadFailure, MutationState,
};
use cao_core::routing::{
    AssetOperation, ExecutionMode, PolicyValidationError, ProfileCapabilities, RequestedWork,
};
use cao_core::run::{
    ArchiveFinalizationChoices, ArchiveFinalizationFailure, ArchiveFinalizationMutationKind,
    ArchivePrecedence, ArchiveReader, CancellationToken, MeshChoices, MeshLevel, ModSelection,
    MutationKind, OptimizationRunResult, PhaseSkipReason, ResizeRatio, RunConfigurationProvider,
    RunDiagnosticCode, RunFailureCode, RunOutcome, RunPhase, RunPhaseRecord, RunPhaseStatus,
    RunProgress, RunRequest, SelectedProfile, SourceCleanup, TextureChoices, TextureResizeChoice,
    WorkChoices,
};
use cao_core::test_support::{
    CallbackConfiguration, FakeArchiveReader, FakeArchiveWriter, FakeBackendFactory,
    FakeVolumeProbe, Observed, RecordingSink, ScriptedToolset, ToolsetConfiguration, entry,
    execute_run, sse_capabilities, sse_profile, write_archive,
};
use common::{
    canonical, no_work_request, request, scratch_dir, test_configuration,
    unsupporting_configuration,
};

/// `FILE_SHARE_READ`: lets `AssetExecutor`'s idempotency check read staged
/// bytes while denying delete sharing to `abandon` and Safety Cleanup.
const SHARE_READ: u32 = 0x1;

/// `FILE_SHARE_WRITE | FILE_SHARE_DELETE`: a handle opened with only these
/// denies other readers while still allowing writes and deletion.
const SHARE_WRITE_DELETE: u32 = 0x2 | 0x4;

/// Executes one request with no observer and a fresh run identity. Requested
/// work runs only through the Run Toolset `configuration` returns.
fn execute(
    request: &RunRequest,
    configuration: Option<&dyn RunConfigurationProvider>,
    stop: &CancellationToken,
) -> OptimizationRunResult {
    execute_run(request, None, configuration, stop)
}

/// Asserts that `SafetyCleanup` was recorded exactly once as the final phase
/// with `Executed` status.
fn assert_safety_cleanup_executed(result: &OptimizationRunResult, context: &str) {
    let cleanup_count = result
        .phases()
        .iter()
        .filter(|record| record.phase() == RunPhase::SafetyCleanup)
        .count();
    assert_eq!(cleanup_count, 1, "{context}: one Safety Cleanup phase");
    let last = result.phases().last().unwrap();
    assert_eq!(
        (last.phase(), last.status()),
        (RunPhase::SafetyCleanup, RunPhaseStatus::Executed),
        "{context}"
    );
}

/// Records staged sibling paths allocated by [`ExecutionTarget::stage`], so a
/// scenario can prove publication, abandonment, or Safety Cleanup removed them.
#[derive(Clone, Default)]
struct ObservedStaged(Arc<Mutex<Vec<PathBuf>>>);

impl ObservedStaged {
    /// Requests a writable staged sibling through `target`, records its path,
    /// and returns that path.
    fn stage(&self, target: &mut ExecutionTarget<'_>) -> Result<PathBuf, AssetBackendError> {
        let staged = target
            .stage()?
            .expect("Apply stages a writable sibling")
            .to_path_buf();
        let mut recorded = self.0.lock().unwrap();
        if !recorded.contains(&staged) {
            recorded.push(staged.clone());
        }
        Ok(staged)
    }

    /// Asserts that at least one attempt staged a sibling and every recorded
    /// sibling was removed by the end of the run.
    fn assert_removed(&self) {
        let recorded = self.0.lock().unwrap();
        assert!(!recorded.is_empty(), "no attempt staged a sibling");
        for path in recorded.iter() {
            assert!(!path.exists(), "{} survived the run", path.display());
        }
    }
}

/// Stages a durable temporary sibling through [`ExecutionTarget::stage`] and
/// holds an open handle without delete sharing so `abandon` and Safety Cleanup
/// leave it registered and record a real `TemporaryArtifactCleanupFailed`.
#[derive(Clone, Default)]
struct LockedStaged(Arc<Mutex<Option<(PathBuf, std::fs::File)>>>);

impl LockedStaged {
    /// Stages a sibling holding the source's exact bytes and keeps it open
    /// with `FILE_SHARE_READ` (no delete sharing): `AssetExecutor`'s
    /// idempotency check succeeds with no mutation while `abandon` and Safety
    /// Cleanup cannot delete the staged file.
    fn stage_locked_identical(
        &self,
        source: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        let staged = target
            .stage()?
            .expect("Apply stages a writable sibling")
            .to_path_buf();
        std::fs::copy(source, &staged).unwrap();
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ)
            .open(&staged)
            .expect("holds the staged sibling open without delete sharing");
        *self.0.lock().unwrap() = Some((staged, handle));
        Ok(())
    }

    /// Stages a sibling with temporary bytes and holds it open with
    /// `share_mode(0)` for failing or panicking attempts so neither `abandon`
    /// nor Safety Cleanup can delete it.
    fn stage_locked_dirty(
        &self,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        let staged = target
            .stage()?
            .expect("Apply stages a writable sibling")
            .to_path_buf();
        std::fs::write(&staged, b"temporary").unwrap();
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&staged)
            .expect("holds the staged sibling open without sharing");
        *self.0.lock().unwrap() = Some((staged, handle));
        Ok(())
    }

    /// The staged temporary path that could not be removed during Safety Cleanup.
    fn path(&self) -> PathBuf {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .expect("an attempt staged a locked sibling")
            .0
            .clone()
    }
}

/// What core's real Archive work staged beneath a Mod Root's reserved
/// `.cao-staging` directory, captured from a fake's hook while the work still
/// held it, so a scenario can prove Safety Cleanup removed it.
#[derive(Clone, Default)]
struct StagedArchiveWork(Arc<Mutex<Vec<PathBuf>>>);

impl StagedArchiveWork {
    /// Records every entry of `root`'s `.cao-staging` except its two control
    /// files, `owner.lock` and `ownership.manifest`, which outlive the run.
    fn capture(&self, root: &Path) {
        let Ok(entries) = std::fs::read_dir(root.join(".cao-staging")) else {
            return;
        };
        let mut staged = self.0.lock().unwrap();
        for entry in entries {
            let path = entry.unwrap().path();
            let control = ["owner.lock", "ownership.manifest"]
                .iter()
                .any(|name| path.file_name() == Some(std::ffi::OsStr::new(name)));
            if !control && !staged.contains(&path) {
                staged.push(path);
            }
        }
    }

    /// Whether any capture found staged work.
    fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }

    /// Asserts the work staged something and Safety Cleanup removed all of it.
    fn assert_removed(&self) {
        let staged = self.0.lock().unwrap();
        assert!(!staged.is_empty(), "the Archive work staged nothing");
        for path in staged.iter() {
            assert!(!path.exists(), "{} survived the run", path.display());
        }
    }
}

/// Origin: RunExecutorTests::noWorkApplyRunTraversesTheStablePhaseSequence,
/// noWorkRunReportsTheSameReasonsInEveryExecutionMode and
/// noWorkRunSucceedsWithoutInventingProgressTotals.
#[test]
fn a_no_work_run_traverses_every_phase_skipping_work_for_the_one_known_reason() {
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        let request = RunRequest::new(
            "SkyrimSE",
            mode,
            no_work_request().mod_selection().clone(),
            Vec::new(),
        );
        let result = execute(
            &request,
            Some(&*test_configuration()),
            &CancellationToken::new(),
        );

        assert_eq!(result.outcome(), RunOutcome::Succeeded);
        assert_eq!(result.final_phase(), RunPhase::ArchiveFinalization);
        let phases: Vec<_> = result
            .phases()
            .iter()
            .map(|record| record.phase())
            .collect();
        assert_eq!(phases, RunPhase::SEQUENCE);
        for record in &result.phases()[1..6] {
            assert_eq!(record.status(), RunPhaseStatus::Skipped);
            assert_eq!(
                record.skip_reason(),
                Some(PhaseSkipReason::NoRequestedWork),
                "{mode:?}"
            );
            assert_eq!(record.progress(), None, "skipped phases invent no totals");
        }
        assert_eq!(result.phases()[0].status(), RunPhaseStatus::Executed);
        assert_eq!(result.phases()[0].skip_reason(), None);
        assert_eq!(result.phases()[6].status(), RunPhaseStatus::Executed);
        assert!(
            result
                .phases()
                .iter()
                .all(|record| record.progress().is_none()),
            "no phase invents a progress total"
        );
        assert_eq!(result.mod_roots().len(), 1);
    }
}

/// A Dry Run's request keeps the Archive work the user chose, so a Dry Run
/// asking only for Archive work has requested work. Its work phases run:
/// Archive extraction and Archive Finalization are both Planned, with
/// nothing to plan in an empty Mod Root; neither is skipped, for being a
/// Dry Run or for having no requested work.
#[test]
fn a_dry_run_asking_only_for_archive_work_plans_both_archive_phases() {
    let request = RunRequest::new(
        "SkyrimSE",
        ExecutionMode::DryRun,
        no_work_request().mod_selection().clone(),
        vec![
            RequestedWork::ArchiveExtraction,
            RequestedWork::ArchiveCreation,
        ],
    );
    assert_eq!(
        request.requested_work(),
        [
            RequestedWork::ArchiveExtraction,
            RequestedWork::ArchiveCreation
        ]
    );

    let result = execute(
        &request,
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    let records: Vec<_> = result
        .phases()
        .iter()
        .map(|record| (record.phase(), record.status(), record.skip_reason()))
        .collect();
    let executed = |phase| (phase, RunPhaseStatus::Executed, None);
    let planned = |phase| (phase, RunPhaseStatus::Planned, None);
    assert_eq!(
        records,
        [
            executed(RunPhase::Preparing),
            executed(RunPhase::DiscoveringArchives),
            planned(RunPhase::ExtractingArchives),
            executed(RunPhase::BuildingEffectiveAssetTree),
            executed(RunPhase::ProcessingAssets),
            planned(RunPhase::ArchiveFinalization),
            executed(RunPhase::SafetyCleanup),
        ]
    );
    assert!(result.archive_extraction_attempts().is_empty());
    assert!(result.archive_finalization().is_none());
    assert!(result.planned_archive_work().is_empty());
}

/// Origin: RunExecutorTests::safetyCleanupRunsOnEveryTerminalPath and
/// safetyCleanupRunsExactlyOnceBeforeTheTerminalResult.
#[test]
fn safety_cleanup_runs_exactly_once_on_every_terminal_path() {
    let root = scratch_dir("executor-cleanup-paths");
    let missing = root.join("missing");
    let working = test_configuration();
    let failing = CallbackConfiguration(Box::new(|_| {
        Err(Error::ConfigurationLoading("unreadable".to_owned()))
    }));
    let cancelled = CancellationToken::new();
    cancelled.cancel();

    let paths: [(
        &str,
        RunRequest,
        &dyn RunConfigurationProvider,
        CancellationToken,
        RunOutcome,
    ); 4] = [
        (
            "success",
            no_work_request(),
            &*working,
            CancellationToken::new(),
            RunOutcome::Succeeded,
        ),
        (
            "configuration failure",
            no_work_request(),
            &failing,
            CancellationToken::new(),
            RunOutcome::Failed,
        ),
        (
            "missing Mod Root",
            RunRequest::new(
                "SkyrimSE",
                ExecutionMode::Apply,
                ModSelection::SingleModRoot(missing),
                Vec::new(),
            ),
            &*working,
            CancellationToken::new(),
            RunOutcome::Failed,
        ),
        (
            "cancellation",
            no_work_request(),
            &*working,
            cancelled,
            RunOutcome::Cancelled,
        ),
    ];
    for (name, request, configuration, stop, outcome) in paths {
        let result = execute(&request, Some(configuration), &stop);

        assert_eq!(result.outcome(), outcome, "{name}");
        assert_safety_cleanup_executed(&result, name);
    }
}

/// Origin: RunExecutorTests::configurationLoadingFailuresAreTerminal and
/// OptimizationRunServiceTests::configurationLoadingFailuresAreTerminalFailures.
#[test]
fn a_configuration_loading_failure_fails_preparing_with_its_detail() {
    let provider = CallbackConfiguration(Box::new(|_| {
        Err(Error::ConfigurationLoading(
            "profile.ini is unreadable".to_owned(),
        ))
    }));
    let result = execute(
        &no_work_request(),
        Some(&provider),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.final_phase(), RunPhase::Preparing);
    assert_eq!(result.failures().len(), 1);
    assert_eq!(
        result.failures()[0].code,
        RunFailureCode::ConfigurationLoadingFailed
    );
    assert_eq!(result.failures()[0].detail, "profile.ini is unreadable");
    assert!(
        result.preparation().is_none(),
        "a failed Preparing exposes no partial facts"
    );
}

/// A panicking configuration provider fails Preparing with ConfigurationLoadingFailed.
#[test]
fn a_panicking_configuration_provider_fails_preparing() {
    let provider = CallbackConfiguration(Box::new(|_| panic!("the provider exploded")));
    let result = execute(
        &no_work_request(),
        Some(&provider),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(
        result.failures()[0].code,
        RunFailureCode::ConfigurationLoadingFailed
    );
    assert!(
        result.failures()[0]
            .detail
            .contains("the provider exploded")
    );
    assert_safety_cleanup_executed(&result, "panicking provider");
}

/// A run without a configuration provider fails Preparing, not its start.
#[test]
fn a_missing_configuration_provider_fails_preparing() {
    let result = execute(&no_work_request(), None, &CancellationToken::new());

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(
        result.failures()[0].code,
        RunFailureCode::ConfigurationLoadingFailed
    );
}

/// Origin: RunExecutorTests::policyConflictsFailPreparing.
#[test]
fn a_request_contradicting_the_profile_fails_preparing_with_every_conflict() {
    let provider = CallbackConfiguration(Box::new(|_| {
        Ok(SelectedProfile::new(ProfileCapabilities::define(
            ".ba2",
            &[],
        )))
    }));
    let root = scratch_dir("executor-policy-conflict");
    let request = request(
        ExecutionMode::Apply,
        &root,
        &[RequestedWork::StandardMeshOptimization],
    );
    let result = execute(&request, Some(&provider), &CancellationToken::new());

    assert_eq!(result.outcome(), RunOutcome::Failed);
    let failure = &result.failures()[0];
    assert_eq!(failure.code, RunFailureCode::PolicyConflict);
    assert_eq!(
        failure.policy_conflicts,
        vec![PolicyValidationError::UnsupportedRequestedAssetKind {
            request: RequestedWork::StandardMeshOptimization,
            kind: cao_core::routing::AssetKind::Mesh,
        }]
    );
}

/// Origin: RunExecutorTests::aNonDirectorySelectionFailsPreparing and
/// OptimizationRunServiceTests::missingModRootsAreTerminalFailures.
#[test]
fn a_selection_that_is_not_an_existing_directory_fails_preparing() {
    let root = scratch_dir("executor-non-directory");
    std::fs::write(root.join("file.txt"), b"not a directory").unwrap();
    for selection in [root.join("missing"), root.join("file.txt")] {
        let request = RunRequest::new(
            "SkyrimSE",
            ExecutionMode::Apply,
            ModSelection::SingleModRoot(selection),
            Vec::new(),
        );
        let result = execute(
            &request,
            Some(&*test_configuration()),
            &CancellationToken::new(),
        );

        assert_eq!(result.outcome(), RunOutcome::Failed);
        assert_eq!(
            result.failures()[0].code,
            RunFailureCode::ModSelectionResolutionFailed
        );
        assert!(result.mod_roots().is_empty());
    }
}

/// Origin: RunExecutorTests::filesystemRootSelectionFailsPreparing (both rows).
#[test]
fn a_filesystem_root_cannot_be_a_mod_root() {
    let drive = std::path::PathBuf::from(format!("{}\\", &env!("CARGO_MANIFEST_DIR")[..2]));
    for selection in [drive.clone(), drive.join(".")] {
        let request = RunRequest::new(
            "SkyrimSE",
            ExecutionMode::DryRun,
            ModSelection::SingleModRoot(selection.clone()),
            Vec::new(),
        );
        let result = execute(
            &request,
            Some(&*test_configuration()),
            &CancellationToken::new(),
        );

        assert_eq!(
            result.outcome(),
            RunOutcome::Failed,
            "{}",
            selection.display()
        );
        assert_eq!(result.final_phase(), RunPhase::Preparing);
        assert_eq!(
            result.failures()[0].code,
            RunFailureCode::ModSelectionResolutionFailed
        );
        assert!(result.preparation().is_none());
        assert_safety_cleanup_executed(&result, "filesystem root");
    }
}

/// Origin: RunExecutorTests::cancellationDuringPreparingPublishesNoPreparation.
#[test]
fn cancellation_during_preparing_publishes_no_preparation() {
    let token = CancellationToken::new();
    let cancelling = {
        let token = token.clone();
        CallbackConfiguration(Box::new(move |_| {
            // The provider finishes its atomic read after cancellation arrives.
            token.cancel();
            Ok(sse_profile())
        }))
    };
    let result = execute(&no_work_request(), Some(&cancelling), &token);

    assert_eq!(result.outcome(), RunOutcome::Cancelled);
    assert!(result.cancellation_observed());
    assert!(result.preparation().is_none());
    let phases: Vec<_> = result
        .phases()
        .iter()
        .map(|record| record.phase())
        .collect();
    assert_eq!(phases, [RunPhase::Preparing, RunPhase::SafetyCleanup]);
    assert_safety_cleanup_executed(&result, "cancel during preparing");
}

/// A real unremovable durable temporary artifact during Safety Cleanup ends
/// the run as Completed With Failures and is retained only in cleanup failures.
#[test]
fn cleanup_failures_complete_with_failures() {
    let root = mod_root("cleanup-failure-cwf", &["textures/a.dds"]);
    let locked = LockedStaged::default();
    let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
        let locked = locked.clone();
        move |path, target| {
            locked.stage_locked_identical(path, target)?;
            Ok(())
        }
    }));

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        Some(&ToolsetConfiguration::sse(toolset)),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    assert_eq!(result.cleanup_failures().len(), 1);
    let failure = &result.cleanup_failures()[0];
    assert_eq!(failure.code, RunFailureCode::TemporaryArtifactCleanupFailed);
    assert_eq!(failure.phase, RunPhase::SafetyCleanup);
    assert_eq!(failure.path, locked.path());
    assert!(
        result.failures().is_empty(),
        "cleanup failures are not Run Failures"
    );
    assert_safety_cleanup_executed(&result, "cleanup failure");
}

/// Cancellation wins over per-artifact Safety Cleanup failures while retaining
/// the cleanup failure in Run Evidence.
#[test]
fn cancellation_wins_over_cleanup_failures() {
    let root = mod_root("cleanup-failure-cancelled", &["textures/a.dds"]);
    let token = CancellationToken::new();
    let locked = LockedStaged::default();
    let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
        let (locked, token) = (locked.clone(), token.clone());
        move |path, target| {
            locked.stage_locked_identical(path, target)?;
            token.cancel();
            Ok(())
        }
    }));

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        Some(&ToolsetConfiguration::sse(toolset)),
        &token,
    );

    assert_eq!(result.outcome(), RunOutcome::Cancelled);
    assert!(result.cancellation_observed());
    assert_eq!(result.cleanup_failures().len(), 1);
    assert_eq!(
        result.cleanup_failures()[0].code,
        RunFailureCode::TemporaryArtifactCleanupFailed
    );
    assert_eq!(result.cleanup_failures()[0].path, locked.path());
    assert!(result.failures().is_empty());
    assert_safety_cleanup_executed(&result, "cancelled with cleanup failure");
}

/// Cancellation requested during an Asset attempt lets the in-flight commit
/// finish, skips remaining Assets and Archive Finalization, retains the
/// Committed Mutation, and runs Safety Cleanup.
#[test]
fn cancelling_between_assets_keeps_committed_mutations_and_cleans_up() {
    let root = scratch_dir("executor-cancel-between-assets");
    common::write_tree(
        &root,
        &["textures/a.dds", "textures/b.dds", "textures/c.dds"],
    );
    let token = CancellationToken::new();
    // Every attempt commits through real staging; the first cancels the run
    // before it returns, as a user clicking Cancel mid-attempt would.
    let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
        let token = token.clone();
        move |_, target| {
            let staged = target.stage()?.expect("Apply stages a writable sibling");
            std::fs::write(staged, b"committed").unwrap();
            token.cancel();
            Ok(())
        }
    }));
    let request = request(
        ExecutionMode::Apply,
        &root,
        &[RequestedWork::NativeTextureOptimization],
    );
    let result = execute(
        &request,
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &token,
    );

    assert_eq!(result.outcome(), RunOutcome::Cancelled);
    assert!(result.cancellation_observed());
    assert_eq!(
        toolset.attempted().len(),
        1,
        "the in-flight attempt finished; no other started"
    );
    assert_eq!(result.asset_attempts().len(), 1);
    let summaries = result.mutation_summaries();
    assert_eq!(summaries.len(), 1);
    assert_eq!(
        (summaries[0].committed, summaries[0].partial_or_unknown),
        (1, 0)
    );
    assert_safety_cleanup_executed(&result, "cancel between assets");
    assert!(
        result.phase(RunPhase::ArchiveFinalization).is_none(),
        "nothing is invented after the stop"
    );
}

/// Origin: RunExecutorTests::requestedWorkIsADeduplicatedClosedSetInEnumerationOrder.
#[test]
fn requested_work_is_a_deduplicated_set_in_enumeration_order() {
    let request = RunRequest::new(
        "SkyrimSE",
        ExecutionMode::Apply,
        ModSelection::SingleModRoot("mods".into()),
        vec![
            RequestedWork::AnimationOptimization,
            RequestedWork::NativeTextureOptimization,
            RequestedWork::AnimationOptimization,
        ],
    );
    assert_eq!(
        request.requested_work(),
        [
            RequestedWork::NativeTextureOptimization,
            RequestedWork::AnimationOptimization
        ]
    );
    assert!(request.requests(RequestedWork::AnimationOptimization));
    assert!(!request.requests(RequestedWork::ArchiveCreation));
}

/// A fresh, canonical Mod Root holding `files`.
fn mod_root(name: &str, files: &[&str]) -> PathBuf {
    let root = canonical(&scratch_dir(&format!("executor/{name}")));
    common::write_tree(&root, files);
    root
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn diagnostic_count(result: &OptimizationRunResult, code: RunDiagnosticCode) -> usize {
    result
        .diagnostics()
        .iter()
        .filter(|diagnostic| diagnostic.code == code)
        .count()
}

/// A provider that ignores the named mods under the SSE-like profile, whose
/// runs work through `toolset`.
fn ignoring(mods: &[&str], toolset: &Arc<ScriptedToolset>) -> ToolsetConfiguration {
    ToolsetConfiguration::new(
        sse_profile().with_ignored_mods(mods.iter().map(|name| (*name).to_owned()).collect()),
        Arc::clone(toolset),
    )
}

/// Each Asset attempt records the canonical prepared Mod Root in Run Evidence,
/// for one Mod Root or Several Mods selected by an absolute or relative path.
#[test]
fn processing_and_evidence_share_the_canonical_mod_root() {
    for (row, several, relative) in [
        ("single-absolute", false, false),
        ("single-relative", false, true),
        ("several-absolute", true, false),
        ("several-relative", true, true),
    ] {
        let selected = canonical(&scratch_dir(&format!("executor/shared-root-{row}")));
        let roots: Vec<PathBuf> = if several {
            vec![selected.join("first"), selected.join("second")]
        } else {
            vec![selected.clone()]
        };
        for root in &roots {
            common::write_tree(root, &["textures/asset.dds"]);
        }
        let path = if relative {
            common::relative_to_working_directory(&selected)
        } else {
            selected.clone()
        };
        let selection = if several {
            ModSelection::ChildModRoots(path)
        } else {
            ModSelection::SingleModRoot(path)
        };
        let request = RunRequest::new(
            "SkyrimSE",
            ExecutionMode::Apply,
            selection,
            vec![RequestedWork::NativeTextureOptimization],
        );
        let toolset = Arc::new(ScriptedToolset::default());

        let result = execute(
            &request,
            Some(&ToolsetConfiguration::sse(toolset)),
            &CancellationToken::new(),
        );

        assert_eq!(result.outcome(), RunOutcome::Succeeded, "{row}");
        assert_eq!(result.asset_attempts().len(), roots.len(), "{row}");
        for (attempt, root) in result.asset_attempts().iter().zip(&roots) {
            assert_eq!(&attempt.mod_root, root, "{row}");
            assert_eq!(
                attempt.asset.execution_path(),
                root.join("textures").join("asset.dds"),
                "{row}"
            );
        }
        assert_safety_cleanup_executed(&result, row);
    }
}

/// A fake writer that panics once it has written an Archive to staging, so
/// core's Archive Finalization fails its first output attempt with an
/// Unexpected Exception that forbids continuation.
fn panicking_writer() -> Arc<FakeArchiveWriter> {
    Arc::new(FakeArchiveWriter::panicking_after_write())
}

/// A Texture conversion that publishes its DDS output and removes its TGA
/// source keeps its committed attempt and canonical Mod Root when a later
/// checkpoint fails or cancels. Cancellation stops before Archive Finalization;
/// the later failure is Archive Finalization's own packer panicking after a
/// write, which the phase contains as an Unexpected Exception.
#[test]
fn a_removed_conversion_keeps_its_attempt_after_a_later_interruption() {
    for cancels in [false, true] {
        let selected = canonical(&scratch_dir(&format!(
            "executor/removed-conversion-{cancels}"
        )));
        let root = selected.join("mod");
        common::write_tree(&root, &["textures/original.tga"]);
        let token = CancellationToken::new();
        let staged = ObservedStaged::default();
        let toolset = ScriptedToolset {
            writer: if cancels {
                Arc::default()
            } else {
                panicking_writer()
            },
            ..ScriptedToolset::default()
        }
        .with_asset_hook({
            let (token, staged) = (token.clone(), staged.clone());
            move |_, target| {
                let staged_path = staged.stage(target)?;
                std::fs::write(&staged_path, b"converted").unwrap();
                if cancels {
                    token.cancel();
                }
                Ok(())
            }
        });
        let toolset = Arc::new(toolset);
        // Archive creation gives the failure row an output to pack.
        let request = RunRequest::new(
            "SkyrimSE",
            ExecutionMode::Apply,
            ModSelection::ChildModRoots(common::relative_to_working_directory(&selected)),
            vec![
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveCreation,
            ],
        );
        // The profile's Conversion Preference turns the requested native
        // Texture work into conversion of the TGA.
        let result = execute(
            &request,
            Some(&*common::converting_configuration(Arc::clone(&toolset))),
            &token,
        );

        let row = if cancels {
            "later cancellation"
        } else {
            "later failure"
        };
        let expected = if cancels {
            RunOutcome::Cancelled
        } else {
            RunOutcome::Failed
        };
        assert_eq!(result.outcome(), expected, "{row}");
        assert!(
            result.failures().is_empty(),
            "{row}: contained by the phase"
        );
        if cancels {
            assert!(result.archive_finalization().is_none(), "{row}");
        } else {
            let finalization = result.archive_finalization().unwrap();
            let [attempt] = finalization.attempts.as_slice() else {
                panic!("{row}: one output attempt: {finalization:?}");
            };
            assert_eq!(
                attempt.outcome.failure_category(),
                Some(ArchiveFinalizationFailure::UnexpectedException)
            );
            assert!(!finalization.safe_to_continue, "{row}");
        }
        assert_safety_cleanup_executed(&result, row);
        staged.assert_removed();
        let attempts = result.asset_attempts();
        assert_eq!(attempts.len(), 1, "{row}");
        assert_eq!(attempts[0].mod_root, root, "{row}");
        assert_eq!(
            attempts[0].asset.execution_path(),
            root.join("textures/original.tga")
        );
        assert!(
            attempts[0]
                .asset
                .operations()
                .contains(AssetOperation::Conversion)
        );
        assert_eq!(
            attempts[0].result.mutation_state(),
            MutationState::Committed
        );
        let summaries = result.mutation_summaries();
        assert_eq!(summaries.len(), 1, "{row}");
        assert_eq!(summaries[0].kind, MutationKind::AssetProcessing);
        assert_eq!(
            (summaries[0].committed, summaries[0].partial_or_unknown),
            (1, 0)
        );
        let progress = result.phase(RunPhase::ProcessingAssets).unwrap().progress();
        assert_eq!(progress.unwrap().completed(), 1, "{row}");
        assert_eq!(
            result.phase(RunPhase::ArchiveFinalization).is_none(),
            cancels,
            "{row}"
        );
        assert!(!root.join("textures/original.tga").exists());
        assert_eq!(read(&root.join("textures/original.dds")), "converted");
    }
}

/// The Mod Root is resolved when each attempt starts: an Asset whose folder
/// was swapped for a directory junction after discovery is attributed to the
/// prepared Mod Root that really contains it, and one that now resolves outside
/// every prepared Mod Root is never offered to the backend.
#[test]
fn an_asset_retargeted_after_discovery_is_attributed_to_the_root_containing_it() {
    for outside in [false, true] {
        let row = if outside { "outside" } else { "sibling" };
        let base = canonical(&scratch_dir(&format!("executor/retargeted-{row}")));
        let mods = base.join("mods");
        let (first, second) = (mods.join("first"), mods.join("second"));
        common::write_tree(&first, &["textures/asset.dds"]);
        let target = if outside {
            base.join("outside")
        } else {
            second.join("retarget")
        };
        std::fs::create_dir_all(&second).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("asset.dds"), "target bytes").unwrap();
        let link = first.join("textures");
        let retargeted = Arc::new(AtomicBool::new(false));
        // Swaps the folder once Processing Assets is recorded, after routing
        // and before the first attempt.
        let sink = RecordingSink::with_hook({
            let (link, target, retargeted) = (link.clone(), target.clone(), retargeted.clone());
            move |observed| {
                if let Observed::Phase(record) = observed
                    && record.phase() == RunPhase::ProcessingAssets
                    && !retargeted.swap(true, Ordering::SeqCst)
                {
                    std::fs::rename(&link, link.with_file_name("moved")).unwrap();
                    common::junction(&link, &target);
                }
            }
        });
        let factory = FakeBackendFactory::default();
        let creations = Arc::clone(&factory.creations);
        let toolset = Arc::new(ScriptedToolset::default().with_backend(factory));
        let request = RunRequest::new(
            "SkyrimSE",
            ExecutionMode::Apply,
            ModSelection::ChildModRoots(mods.clone()),
            vec![RequestedWork::NativeTextureOptimization],
        );
        let result = execute_run(
            &request,
            Some(&sink),
            Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
            &CancellationToken::new(),
        );
        std::fs::remove_dir(&link).unwrap();

        assert!(retargeted.load(Ordering::SeqCst), "{row}");
        let attempt = &result.asset_attempts()[0];
        assert_eq!(
            attempt.asset.execution_path(),
            link.join("asset.dds"),
            "{row}"
        );
        if outside {
            assert_eq!(result.outcome(), RunOutcome::Failed, "{row}");
            assert_eq!(result.asset_attempts().len(), 1, "{row}");
            assert_eq!(
                creations.load(Ordering::SeqCst),
                0,
                "{row}: out-of-root asset is rejected before backend creation"
            );
            assert!(toolset.attempted().is_empty(), "{row}: never offered");
            assert_eq!(attempt.mod_root, PathBuf::new(), "{row}");
            assert_eq!(
                attempt.result.failure(),
                Some(AssetExecutionFailure::BackendException),
                "{row}"
            );
            assert!(!attempt.result.safe_to_continue(), "{row}");
        } else {
            assert_eq!(
                creations.load(Ordering::SeqCst),
                1,
                "{row}: attributed asset reaches backend creation"
            );
            assert_eq!(
                result.outcome(),
                RunOutcome::CompletedWithFailures,
                "{row}: real Apply confinement refuses the junction-retargeted destination"
            );
            assert_eq!(attempt.mod_root, second, "{row}");
            assert_eq!(
                attempt.result.failure(),
                Some(AssetExecutionFailure::StagingFailed),
                "{row}"
            );
            assert!(attempt.result.safe_to_continue(), "{row}");
        }
        assert_eq!(read(&target.join("asset.dds")), "target bytes", "{row}");
        assert_safety_cleanup_executed(&result, row);
    }
}

/// Origin: RunExecutorTests::productionWorkApplicability (the empty
/// requested work, Dry Run evaluation and empty Dry Run rows). Applicable
/// work with nothing to do still processes Assets against a 0/0 account; Dry
/// Run evaluates Assets and plans extraction and finalization with nothing
/// to plan; nothing is extracted or staged. A run always executes Archive Finalization in Apply,
/// where with nothing to pack it plans no output and prunes nothing: the C++
/// row without a finalizer, skipped for no requested work, has no Toolset
/// equivalent.
#[test]
fn applicable_work_reports_its_phases_whether_or_not_there_is_anything_to_do() {
    // (row, mode, has an Asset)
    let rows = [
        ("empty requested work", ExecutionMode::Apply, false),
        ("dry run evaluation", ExecutionMode::DryRun, true),
        ("empty dry run", ExecutionMode::DryRun, false),
    ];
    for (index, (row, mode, has_asset)) in rows.into_iter().enumerate() {
        let root = mod_root(&format!("applicability-{index}"), &[]);
        if has_asset {
            std::fs::write(root.join("asset.dds"), "untouched").unwrap();
        }
        let toolset = Arc::new(ScriptedToolset::default());
        let request = request(
            mode,
            &root,
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveExtraction,
            ],
        );
        let result = execute(
            &request,
            Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
            &CancellationToken::new(),
        );

        assert_eq!(result.outcome(), RunOutcome::Succeeded, "{row}");
        let total = usize::from(has_asset);
        assert_eq!(toolset.attempted().len(), total, "{row}");
        assert!(result.archive_extraction_attempts().is_empty(), "{row}");
        assert_eq!(
            result.archive_finalization().is_some(),
            mode == ExecutionMode::Apply,
            "{row}"
        );
        assert!(toolset.writer.writes().is_empty(), "{row}");
        assert!(result.mutation_summaries().is_empty(), "{row}");
        // Nothing to do stages nothing, in either mode.
        assert!(!root.join(".cao-staging").exists(), "{row}");
        assert_safety_cleanup_executed(&result, row);
        assert!(result.routing_ledger().is_some(), "{row}");
        assert_eq!(
            result.phase(RunPhase::ProcessingAssets),
            Some(&RunPhaseRecord::executed(
                RunPhase::ProcessingAssets,
                Some(RunProgress::determinate(total, total, 0))
            )),
            "{row}"
        );
        let finalization = result.phase(RunPhase::ArchiveFinalization).unwrap();
        if mode == ExecutionMode::DryRun {
            assert_eq!(
                result.phase(RunPhase::ExtractingArchives),
                Some(&RunPhaseRecord::planned(RunPhase::ExtractingArchives)),
                "{row}"
            );
            // No Archive creation is requested, and the Mod Root holds no
            // Archive, so nothing is planned.
            assert_eq!(
                finalization,
                &RunPhaseRecord::planned(RunPhase::ArchiveFinalization),
                "{row}"
            );
            assert!(result.planned_archive_work().is_empty(), "{row}");
        } else {
            assert_eq!(finalization.status(), RunPhaseStatus::Executed, "{row}");
            assert_eq!(finalization.skip_reason(), None, "{row}");
            assert_eq!(
                finalization.progress(),
                Some(RunProgress::determinate(0, 0, 0)),
                "{row}: no output is planned"
            );
            let finalized = result.archive_finalization().unwrap();
            assert!(finalized.attempts.is_empty(), "{row}");
            assert!(finalized.mutations.is_empty(), "{row}");
        }
        if has_asset {
            assert_eq!(read(&root.join("asset.dds")), "untouched", "{row}");
        }
    }
}

/// Processing Assets is published before any Asset attempt and Archive
/// Finalization before its writer packs the first Archive, and the whole
/// canonical Run Phase sequence is published in order.
#[test]
fn each_work_phase_is_published_before_its_work_starts() {
    // In a folder, since Archive Finalization never packs a root-level file.
    let root = mod_root("phases-precede-work", &["textures/texture.dds"]);
    let published = Arc::new(Mutex::new(Vec::<RunPhase>::new()));
    let sink = RecordingSink::with_hook({
        let published = published.clone();
        move |observed| {
            if let Observed::Phase(record) = observed {
                let mut published = published.lock().unwrap();
                // Progress updates republish the current phase.
                if published.last() != Some(&record.phase()) {
                    published.push(record.phase());
                }
            }
        }
    });
    let last_published = {
        let published = published.clone();
        move || published.lock().unwrap().last().copied()
    };
    // What was last published as the packer wrote each Archive, read after
    // the run rather than asserted inside the packer.
    let published_at_write = Arc::new(Mutex::new(Vec::<Option<RunPhase>>::new()));
    let writer = FakeArchiveWriter {
        after_write: Some(Box::new({
            let (last_published, published_at_write) =
                (last_published.clone(), published_at_write.clone());
            move |_| published_at_write.lock().unwrap().push(last_published())
        })),
        ..FakeArchiveWriter::default()
    };
    // A failed assertion in the Asset backend hook is contained as an unsafe
    // attempt, so the run is not Succeeded.
    let toolset = Arc::new(
        ScriptedToolset {
            writer: Arc::new(writer),
            ..ScriptedToolset::default()
        }
        .with_asset_hook(move |_, _| {
            assert_eq!(last_published(), Some(RunPhase::ProcessingAssets));
            Ok(())
        }),
    );
    let result = execute_run(
        &request(
            ExecutionMode::Apply,
            &root,
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveCreation,
            ],
        ),
        Some(&sink),
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &CancellationToken::new(),
    );

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?} {:?}",
        result.failures(),
        result.archive_finalization()
    );
    assert_eq!(result.asset_attempts().len(), 1);
    let [packed] = result.archive_finalization().unwrap().attempts.as_slice() else {
        panic!("one output: {:?}", result.archive_finalization());
    };
    assert!(packed.succeeded(), "{:?}", packed.outcome);
    assert_eq!(
        *published_at_write.lock().unwrap(),
        [Some(RunPhase::ArchiveFinalization)]
    );
    assert_eq!(*published.lock().unwrap(), RunPhase::SEQUENCE);
}

/// Origin: RunExecutorTests::preparingDiagnosticsSurviveWork. A Mod Exclusion
/// found during Preparing is still in the terminal result after work ran,
/// with no observer at all.
#[test]
fn a_preparing_diagnostic_survives_work_without_an_observer() {
    let mods = canonical(&scratch_dir("executor/preparing-diagnostic"));
    std::fs::create_dir_all(mods.join("ignored")).unwrap();
    std::fs::create_dir_all(mods.join("selected")).unwrap();
    let request = RunRequest::new(
        "SkyrimSE",
        ExecutionMode::Apply,
        ModSelection::ChildModRoots(mods.clone()),
        vec![RequestedWork::NativeTextureOptimization],
    );
    let toolset = Arc::new(ScriptedToolset::default());

    let result = execute(
        &request,
        Some(&ignoring(&["ignored"], &toolset)),
        &CancellationToken::new(),
    );

    assert_safety_cleanup_executed(&result, "preparing diagnostic");
    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    assert!(result.routing_ledger().is_some());
    assert_eq!(result.diagnostics().len(), 1);
    let diagnostic = &result.diagnostics()[0];
    assert_eq!(diagnostic.code, RunDiagnosticCode::IgnoredModExcluded);
    assert_eq!(diagnostic.phase, RunPhase::Preparing);
    assert_eq!(diagnostic.path, mods.join("ignored"));
    assert!(!diagnostic.detail.is_empty());
}

/// A linked-entry diagnostic found during discovery is published after the
/// Asset attempt and before Archive Finalization: cancelling from it skips
/// finalization, and a panicking observer—at that diagnostic or at
/// Preparing's—records one `ObserverFailed` diagnostic and never a Run Failure.
#[test]
fn a_discovery_diagnostic_follows_the_attempt_and_can_cancel_finalization() {
    // (row, panics at the Preparing diagnostic, panics at the work diagnostic, cancels)
    let rows = [
        ("cancel diagnostic", false, false, true),
        ("panicking diagnostics", true, true, false),
        ("cancel then panic", true, true, true),
    ];
    for (index, (row, panics_preparing, panics_work, cancels)) in rows.into_iter().enumerate() {
        let mods = canonical(&scratch_dir(&format!("executor/diagnostic-order-{index}")));
        let selected = mods.join("selected");
        common::write_tree(&mods, &["selected/asset.dds", "ignored/external.dds"]);
        let link = selected.join("linked");
        common::junction(&link, &mods.join("ignored"));
        let token = CancellationToken::new();
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let sink = RecordingSink::with_hook({
            let (order, token) = (order.clone(), token.clone());
            move |observed| match observed {
                Observed::Diagnostic(diagnostic)
                    if diagnostic.code == RunDiagnosticCode::IgnoredModExcluded =>
                {
                    order.lock().unwrap().push("preparing");
                    if panics_preparing {
                        panic!("the Preparing diagnostic observer panicked");
                    }
                }
                Observed::Diagnostic(diagnostic)
                    if diagnostic.code == RunDiagnosticCode::LinkedEntryExcluded =>
                {
                    order.lock().unwrap().push("work diagnostic");
                    if cancels {
                        token.cancel();
                    }
                    if panics_work {
                        panic!("the work diagnostic observer panicked");
                    }
                }
                Observed::Phase(record) if record.phase() == RunPhase::SafetyCleanup => {
                    order.lock().unwrap().push("cleanup");
                }
                _ => {}
            }
        });
        let staged = ObservedStaged::default();
        let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
            let (order, staged) = (order.clone(), staged.clone());
            move |path, target| {
                let staged_path = staged.stage(target)?;
                std::fs::copy(path, &staged_path).unwrap();
                order.lock().unwrap().push("asset");
                Ok(())
            }
        }));
        let request = RunRequest::new(
            "SkyrimSE",
            ExecutionMode::Apply,
            ModSelection::ChildModRoots(mods.clone()),
            vec![RequestedWork::NativeTextureOptimization],
        );
        let result = execute_run(
            &request,
            Some(&sink),
            Some(&ignoring(&["ignored"], &toolset)),
            &token,
        );
        std::fs::remove_dir(&link).unwrap();

        let expected = if cancels {
            RunOutcome::Cancelled
        } else {
            RunOutcome::Succeeded
        };
        assert_eq!(result.outcome(), expected, "{row}");
        assert_eq!(
            *order.lock().unwrap(),
            ["preparing", "asset", "work diagnostic", "cleanup"],
            "{row}"
        );
        assert_eq!(result.asset_attempts().len(), 1, "{row}");
        assert_eq!(result.archive_finalization().is_some(), !cancels, "{row}");
        assert_eq!(
            result.phase(RunPhase::ArchiveFinalization).is_none(),
            cancels,
            "{row}"
        );
        assert_eq!(
            diagnostic_count(&result, RunDiagnosticCode::IgnoredModExcluded),
            1
        );
        assert_eq!(
            diagnostic_count(&result, RunDiagnosticCode::LinkedEntryExcluded),
            1
        );
        assert_eq!(
            diagnostic_count(&result, RunDiagnosticCode::ObserverFailed),
            usize::from(panics_preparing) + usize::from(panics_work),
            "{row}"
        );
        assert!(result.failures().is_empty(), "{row}");
        assert_safety_cleanup_executed(&result, row);
        staged.assert_removed();
    }
}

/// An observer panicking on the first attempt's progress keeps the failed
/// attempt; the panic becomes an `ObserverFailed` diagnostic, and only
/// cancellation skips Archive Finalization.
#[test]
fn a_panicking_progress_observer_keeps_the_failed_attempt() {
    for cancels in [false, true] {
        let row = if cancels {
            "cancel then panic"
        } else {
            "panic"
        };
        let root = mod_root(&format!("progress-observer-{cancels}"), &[]);
        std::fs::write(root.join("asset.dds"), "original").unwrap();
        let token = CancellationToken::new();
        let sink = RecordingSink::with_hook({
            let token = token.clone();
            move |observed| {
                if let Observed::Phase(record) = observed
                    && record.phase() == RunPhase::ProcessingAssets
                    && record
                        .progress()
                        .is_some_and(|progress| progress.completed() == 1)
                {
                    if cancels {
                        token.cancel();
                    }
                    panic!("the progress observer panicked");
                }
            }
        });
        let staged = ObservedStaged::default();
        let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
            let staged = staged.clone();
            move |_, target| {
                let staged_path = staged.stage(target)?;
                std::fs::write(&staged_path, b"temporary").unwrap();
                Err(AssetBackendError::Save(
                    "controlled recoverable failure".to_owned(),
                ))
            }
        }));
        let result = execute_run(
            &request(
                ExecutionMode::Apply,
                &root,
                &[RequestedWork::NativeTextureOptimization],
            ),
            Some(&sink),
            Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
            &token,
        );

        let expected = if cancels {
            RunOutcome::Cancelled
        } else {
            RunOutcome::CompletedWithFailures
        };
        assert_eq!(result.outcome(), expected, "{row}");
        assert_eq!(result.asset_attempts().len(), 1, "{row}");
        let attempt = &result.asset_attempts()[0].result;
        assert_eq!(attempt.failure(), Some(AssetExecutionFailure::SaveFailed));
        assert_eq!(attempt.message(), "Failed to save Texture.");
        assert_eq!(attempt.service_detail(), "controlled recoverable failure");
        assert!(result.failures().is_empty(), "{row}");
        assert!(
            !sink
                .observed()
                .iter()
                .any(|observed| matches!(observed, Observed::Failure(_))),
            "{row}"
        );
        assert_eq!(
            result.phase(RunPhase::ProcessingAssets).unwrap().progress(),
            Some(RunProgress::determinate(1, 0, 1)),
            "{row}"
        );
        assert_eq!(
            diagnostic_count(&result, RunDiagnosticCode::ObserverFailed),
            1,
            "{row}"
        );
        assert_eq!(result.archive_finalization().is_some(), !cancels, "{row}");
        assert_safety_cleanup_executed(&result, row);
        staged.assert_removed();
        assert_eq!(read(&root.join("asset.dds")), "original", "{row}");
    }
}

/// Audit FS-2. A Loose Asset optimized through staging, then packed with its
/// source deleted, leaves its folders empty, and Archive Finalization prunes
/// them: staging released each folder's pin with the last sibling beneath
/// it, instead of holding every pin, which denies deletion, until Safety
/// Cleanup.
#[test]
fn folders_an_optimized_and_packed_asset_leaves_empty_are_pruned() {
    let root = mod_root("optimize-pack-prune", &[]);
    let texture = root.join("textures/armor/cuirass.dds");
    std::fs::create_dir_all(texture.parent().unwrap()).unwrap();
    std::fs::write(&texture, "original").unwrap();
    let toolset = Arc::new(ScriptedToolset::default().with_asset_hook(|_, target| {
        let staged = target.stage()?.expect("Apply stages a writable sibling");
        std::fs::write(staged, b"optimized").unwrap();
        Ok(())
    }));
    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveCreation,
            ],
        ),
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded, "{result:?}");
    assert_eq!(result.asset_attempts().len(), 1);
    let finalization = result.archive_finalization().unwrap();
    assert_eq!(finalization.attempts.len(), 1, "{finalization:?}");
    assert!(finalization.attempts[0].succeeded());
    assert!(!texture.exists(), "the packed source was deleted");
    assert!(
        !root.join("textures").exists(),
        "the folders the packed Texture left empty were not pruned"
    );
    assert!(
        finalization.mutations.iter().any(|mutation| {
            mutation.kind == ArchiveFinalizationMutationKind::EmptyDirectoryPruning
                && mutation.count == 2
        }),
        "{:?}",
        finalization.mutations
    );
}

/// Mixed Asset and Archive Finalization successes and failures complete with
/// failures, and every fact is owned by the result once the services are gone.
///
/// The real Archive Finalization packs the unrouted Mesh into a Standard
/// Archive, which commits, then fails to write the Textures Archive: one of
/// its sources is held open against reads once Asset processing reaches it.
#[test]
fn mixed_asset_evidence_outlives_every_service() {
    let root = mod_root("mixed-evidence", &["meshes/packed.nif"]);
    let (a, b) = (root.join("textures/a.dds"), root.join("textures/b.dds"));
    std::fs::create_dir_all(root.join("textures")).unwrap();
    for texture in [&a, &b] {
        std::fs::write(texture, "original").unwrap();
    }
    // Held open against reads from the `b.dds` attempt onwards so the
    // destination capture succeeds before the hook runs, while Archive
    // Finalization's read of `b.dds` fails.
    let unreadable = Arc::new(Mutex::new(None));
    let (result, writes) = {
        let staged = ObservedStaged::default();
        let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
            let (staged, unreadable) = (staged.clone(), Arc::clone(&unreadable));
            move |path, target| {
                if path.ends_with("a.dds") {
                    let staged_path = staged.stage(target)?;
                    std::fs::write(&staged_path, b"committed").unwrap();
                    Ok(())
                } else {
                    let handle = std::fs::OpenOptions::new()
                        .write(true)
                        .share_mode(SHARE_WRITE_DELETE)
                        .open(path)
                        .unwrap();
                    *unreadable.lock().unwrap() = Some(handle);
                    Err(AssetBackendError::Load(LoadFailure::Unreadable(
                        "raw detail".to_owned(),
                    )))
                }
            }
        }));
        let result = execute(
            &request(
                ExecutionMode::Apply,
                &root,
                &[
                    RequestedWork::NativeTextureOptimization,
                    RequestedWork::ArchiveCreation,
                ],
            ),
            Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
            &CancellationToken::new(),
        );
        assert_safety_cleanup_executed(&result, "mixed evidence");
        staged.assert_removed();
        (result, toolset.writer.writes())
    };
    drop(unreadable);

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    let ledger = result.routing_ledger().unwrap();
    let routed: Vec<_> = ledger
        .routed_assets()
        .iter()
        .map(|asset| asset.execution_path().to_path_buf())
        .collect();
    assert_eq!(routed, [a.clone(), b.clone()]);
    let attempts = result.asset_attempts();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].mod_root, root);
    assert_eq!(attempts[0].asset.execution_path(), a);
    assert_eq!(
        attempts[0].result.mutation_state(),
        MutationState::Committed
    );
    let failed = &attempts[1].result;
    assert_eq!(attempts[1].mod_root, root);
    assert_eq!(failed.failure(), Some(AssetExecutionFailure::ReadFailed));
    assert_eq!(failed.mutation_state(), MutationState::None);
    assert_eq!(failed.affected_path(), b);
    assert_eq!(failed.operation(), "load_texture");
    assert_eq!(failed.service_detail(), "raw detail");
    assert!(failed.safe_to_continue());
    assert_eq!(
        result.phase(RunPhase::ProcessingAssets).unwrap().progress(),
        Some(RunProgress::determinate(2, 1, 1))
    );
    assert!(result.failures().is_empty());
    let finalization = result.archive_finalization().unwrap();
    assert_eq!(finalization.attempts.len(), 2, "{finalization:?}");
    let (packed, unwritten) = (&finalization.attempts[0], &finalization.attempts[1]);
    assert!(packed.succeeded(), "{:?}", packed.outcome);
    assert_eq!(packed.mod_root, root);
    assert_eq!(packed.outcome.mutation(), MutationState::Committed);
    let failure = unwritten.outcome.failure().expect("an Operation Failure");
    assert_eq!(failure.category(), ArchiveFinalizationFailure::WriteFailed);
    assert_eq!(unwritten.mod_root, root);
    assert_eq!(unwritten.outcome.mutation(), MutationState::None);
    assert!(unwritten.safe_to_continue());
    assert!(
        failure.detail().contains("b.dds"),
        "the detail names the unreadable source: {}",
        failure.detail()
    );
    assert!(!unwritten.archive_path.exists());
    // Pruning still runs after a recoverable failure: the packed Mesh's
    // folder is empty once its source is deleted.
    assert_eq!(
        finalization
            .mutations
            .iter()
            .map(|mutation| (mutation.kind, mutation.count))
            .collect::<Vec<_>>(),
        [
            (ArchiveFinalizationMutationKind::PluginCreation, 1),
            (ArchiveFinalizationMutationKind::EmptyDirectoryPruning, 1),
        ]
    );
    assert_eq!(
        writes
            .iter()
            .map(|write| write.names.clone())
            .collect::<Vec<_>>(),
        [["meshes/packed.nif"]]
    );
    let summaries: Vec<_> = result
        .mutation_summaries()
        .iter()
        .map(|summary| {
            (
                &summary.mod_root,
                summary.kind,
                summary.committed,
                summary.partial_or_unknown,
            )
        })
        .collect();
    assert_eq!(
        summaries,
        [
            (&root, MutationKind::AssetProcessing, 1, 0),
            // The committed Archive, its Loading Plugin and the pruned folder.
            (&root, MutationKind::ArchiveFinalization, 3, 0),
        ]
    );
    assert!(result.cleanup_failures().is_empty());
    assert_eq!(read(&a), "committed");
    assert_eq!(read(&b), "original");
    assert!(!root.join("meshes").exists());
    assert_eq!(
        FakeArchiveReader::default()
            .list_entries(&packed.archive_path)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>(),
        ["meshes/packed.nif"]
    );
    assert_eq!(
        result.phases().last().unwrap().phase(),
        RunPhase::SafetyCleanup
    );
}

/// Origin: RunExecutorTests::archiveFinalizationCancellationRetainsCommittedOutput.
/// A cancelled finalization keeps its committed output, and the run is
/// Cancelled after Safety Cleanup.
///
/// The Mod Root plans a Standard and a Textures Archive. Cancellation arrives
/// as the packer writes the first; that atomic attempt still finishes, and
/// Archive Finalization observes the stop before the second output.
#[test]
fn a_cancelled_finalization_keeps_its_committed_output() {
    let root = mod_root(
        "finalization-cancelled",
        &["meshes/packed.nif", "textures/unpacked.dds"],
    );
    let token = CancellationToken::new();
    let staged = StagedArchiveWork::default();
    let writer = FakeArchiveWriter {
        after_write: Some(Box::new({
            let (token, staged, root) = (token.clone(), staged.clone(), root.clone());
            move |_| {
                staged.capture(&root);
                token.cancel();
            }
        })),
        ..FakeArchiveWriter::default()
    };
    let toolset = Arc::new(ScriptedToolset {
        writer: Arc::new(writer),
        ..ScriptedToolset::default()
    });
    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::ArchiveCreation],
        ),
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &token,
    );

    assert_eq!(
        toolset.writer.writes().len(),
        1,
        "the second is never written"
    );
    assert_safety_cleanup_executed(&result, "cancelled finalization");
    assert_eq!(result.outcome(), RunOutcome::Cancelled);
    assert_eq!(result.final_phase(), RunPhase::ArchiveFinalization);
    assert!(result.cancellation_observed());
    assert!(result.failures().is_empty());
    let finalization = result.archive_finalization().unwrap();
    assert!(finalization.cancelled);
    assert_eq!(finalization.attempts.len(), 1);
    let committed = &finalization.attempts[0];
    assert!(committed.succeeded(), "{:?}", committed.outcome);
    assert_eq!(committed.mod_root, root);
    assert_eq!(committed.outcome.mutation(), MutationState::Committed);
    assert!(committed.safe_to_continue());
    let progress = result
        .phase(RunPhase::ArchiveFinalization)
        .unwrap()
        .progress()
        .unwrap();
    assert_eq!((progress.total(), progress.completed()), (2, 1));
    assert!(result.cleanup_failures().is_empty());
    staged.assert_removed();
    assert_eq!(
        FakeArchiveReader::default()
            .list_entries(&committed.archive_path)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>(),
        ["meshes/packed.nif"]
    );
    assert!(
        !root.join("meshes/packed.nif").exists(),
        "its source is packed"
    );
    assert!(
        root.join("meshes").exists(),
        "a cancelled phase prunes nothing"
    );
    assert_eq!(
        read(&root.join("textures/unpacked.dds")),
        "textures/unpacked.dds"
    );
}

/// Origin: RunExecutorTests::missingPlannedLoadingPluginFailsRunWithArchiveCommit.
/// An output whose Loading Plugin failed after its Archive committed fails
/// the run, and the committed Archive still counts as a mutation.
///
/// A competing creator takes the planned Dummy Plugin name after planning,
/// as Archive Finalization's first capacity sample runs, so the Archive
/// commits and its Loading Plugin cannot be created.
#[test]
fn a_committed_archive_without_its_loading_plugin_fails_the_run() {
    let root = mod_root("missing-loading-plugin", &["textures/asset.dds"]);
    let source = root.join("textures/asset.dds");
    let planned_plugin = root.join("missing-loading-plugin.esp");
    let competitor = planned_plugin.clone();
    let occupied = AtomicBool::new(false);
    let toolset = Arc::new(ScriptedToolset {
        volume_probe: Arc::new(FakeVolumeProbe::default().with_capacity(move |_| {
            if !occupied.swap(true, Ordering::SeqCst) {
                std::fs::write(&competitor, "competing plugin").unwrap();
            }
            None
        })),
        ..ScriptedToolset::default()
    });
    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::ArchiveCreation],
        ),
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.final_phase(), RunPhase::ArchiveFinalization);
    assert!(result.failures().is_empty(), "{:?}", result.failures());
    let finalization = result.archive_finalization().unwrap();
    assert_eq!(finalization.attempts.len(), 1);
    let attempt = &finalization.attempts[0];
    assert_eq!(
        attempt.outcome.failure_category(),
        Some(ArchiveFinalizationFailure::PluginCreationFailed),
        "{:?}",
        attempt.outcome
    );
    assert_eq!(attempt.outcome.mutation(), MutationState::Committed);
    assert!(!attempt.safe_to_continue());
    assert!(!finalization.safe_to_continue);
    assert_eq!(result.mutation_summaries().len(), 1);
    assert_eq!(result.mutation_summaries()[0].committed, 1);
    assert!(attempt.archive_path.exists());
    assert!(source.exists());
    assert_eq!(read(&planned_plugin), "competing plugin");
}

/// Cancellation requested inside an attempt that panics leaves an unsafe
/// PartialOrUnknown mutation: the run ends Failed rather than Cancelled,
/// Safety Cleanup removes the abandoned staged sibling, and pending Assets
/// are never touched.
#[test]
fn an_unsafe_attempt_cancelled_mid_flight_fails_and_leaves_pending_work_untouched() {
    let root = mod_root("unsafe-cancelled-attempt", &[]);
    std::fs::write(root.join("a.dds"), "original").unwrap();
    std::fs::write(root.join("b.dds"), "unattempted").unwrap();
    let token = CancellationToken::new();
    let staged = ObservedStaged::default();
    let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
        let (token, staged) = (token.clone(), staged.clone());
        move |_, target| {
            let staged_path = staged.stage(target)?;
            std::fs::write(&staged_path, b"partial").unwrap();
            token.cancel();
            panic!("publication left the output unknown");
        }
    }));
    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &token,
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert!(result.cancellation_observed());
    assert_eq!(result.asset_attempts().len(), 1);
    assert!(result.archive_finalization().is_none());
    assert_eq!(result.routing_ledger().unwrap().routed_assets().len(), 2);
    let attempt = &result.asset_attempts()[0];
    assert_eq!(attempt.mod_root, root);
    assert_eq!(attempt.asset.execution_path(), root.join("a.dds"));
    assert_eq!(
        attempt.result.mutation_state(),
        MutationState::PartialOrUnknown
    );
    assert!(!attempt.result.safe_to_continue());
    assert_eq!(
        result.phase(RunPhase::ProcessingAssets).unwrap().progress(),
        Some(RunProgress::determinate(2, 0, 1))
    );
    assert!(result.phase(RunPhase::ArchiveFinalization).is_none());
    assert_safety_cleanup_executed(&result, "unsafe cancelled attempt");
    staged.assert_removed();
    assert_eq!(read(&root.join("a.dds")), "original");
    assert_eq!(read(&root.join("b.dds")), "unattempted");
}

/// Origin: RunExecutorTests::discoveryDiagnosticsSurviveInterruption: a
/// linked entry diagnosed by the Archive pass is retained when discovery then
/// fails, and no routing is invented. The later failure is a shortage found
/// by the Capacity Check, the one Toolset port discovery calls after the
/// Archive pass, so the run selects an Archive; nothing holds the run's
/// registry that early, so no temporary is staged. A panicking probe would
/// no longer fail discovery: it is unknown capacity, which passes (#592).
#[test]
fn a_discovery_diagnostic_survives_a_failure_later_in_discovery() {
    let root = mod_root("diagnostic-survives-failure", &["textures/asset.dds"]);
    write_archive(
        &root.join("content.bsa"),
        &[entry("textures/archived.dds", b"archived")],
    );
    let outside = canonical(&scratch_dir("executor/diagnostic-survives-failure-outside"));
    let link = root.join("linked");
    common::junction(&link, &outside);
    let toolset = Arc::new(ScriptedToolset {
        volume_probe: Arc::new(FakeVolumeProbe::default().with_capacity(|_| Some(0))),
        ..ScriptedToolset::default()
    });
    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveExtraction,
            ],
        ),
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &CancellationToken::new(),
    );
    std::fs::remove_dir(&link).unwrap();

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.failures().len(), 1);
    assert_eq!(
        result.failures()[0].code,
        RunFailureCode::ArchiveInsufficientCapacity,
        "{:?}",
        result.failures()
    );
    assert_eq!(result.failures()[0].phase, RunPhase::DiscoveringArchives);
    assert_eq!(result.diagnostics().len(), 1);
    assert_eq!(
        result.diagnostics()[0].code,
        RunDiagnosticCode::LinkedEntryExcluded
    );
    assert_eq!(result.diagnostics()[0].path, link);
    assert!(result.routing_ledger().is_none());
    assert!(result.archive_extraction_attempts().is_empty());
    assert!(root.join("content.bsa").exists(), "nothing is extracted");
    assert!(result.phase(RunPhase::ArchiveFinalization).is_none());
    assert_safety_cleanup_executed(&result, "discovery diagnostic survives failure");
}

/// Origin: RunExecutorTests::workPreparationFailurePreservesStaleArtifacts.
/// Work configuration is read with the Run Configuration, in the same
/// profile read that builds the Run Toolset, so work configuration that
/// fails during Preparing fails that read and stops the run before staging
/// recovery: the crashed run's leftover is kept, no Toolset exists for work
/// to start through, and Safety Cleanup still runs once.
#[test]
fn a_failing_work_configuration_leaves_stale_staging_untouched() {
    let root = mod_root("work-preparation-failure", &["textures/a.dds"]);
    let leftover = common::crashed_run_leftover(&root, "textures/a.dds");
    let provider = CallbackConfiguration(Box::new(|_| {
        Err(Error::ConfigurationLoading(
            "FilesToNotPack.txt is unreadable".to_owned(),
        ))
    }));
    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        Some(&provider),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.final_phase(), RunPhase::Preparing);
    assert_eq!(
        result.failures()[0].code,
        RunFailureCode::ConfigurationLoadingFailed
    );
    assert_eq!(
        result.failures()[0].detail,
        "FilesToNotPack.txt is unreadable"
    );
    assert!(result.preparation().is_none());
    assert_eq!(read(&leftover), "partial output");
    assert_safety_cleanup_executed(&result, "failing work configuration");
}

/// Stale staging is recovered before work, the run's own staging shares the
/// same recovery area, the committed Asset survives, and run-owned
/// temporaries are cleaned once whether or not Archive Finalization later
/// fails with a panicking writer.
#[test]
fn recovered_and_run_owned_staging_are_cleaned_even_after_a_later_failure() {
    for fails in [false, true] {
        let row = if fails {
            "failure after commit"
        } else {
            "completed"
        };
        let root = mod_root(
            &format!("shared-recovery-{fails}"),
            &["textures/texture.dds"],
        );
        let leftover = common::crashed_run_leftover(&root, "textures/texture.dds");
        let staged = ObservedStaged::default();
        let toolset = ScriptedToolset {
            writer: if fails {
                panicking_writer()
            } else {
                Arc::default()
            },
            ..ScriptedToolset::default()
        }
        .with_asset_hook({
            let staged = staged.clone();
            move |_, target| {
                let staged_path = staged.stage(target)?;
                std::fs::write(&staged_path, b"committed asset").unwrap();
                Ok(())
            }
        });
        let toolset = Arc::new(toolset);
        // Archive creation gives the failure row an output to pack.
        let work: &[RequestedWork] = if fails {
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveCreation,
            ]
        } else {
            &[RequestedWork::NativeTextureOptimization]
        };

        let result = execute(
            &request(ExecutionMode::Apply, &root, work),
            Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
            &CancellationToken::new(),
        );

        assert!(
            result.failures().is_empty(),
            "{row}: {:?}",
            result.failures()
        );
        if fails {
            assert_eq!(result.outcome(), RunOutcome::Failed, "{row}");
            let finalization = result.archive_finalization().unwrap();
            assert_eq!(
                finalization.attempts[0].outcome.failure_category(),
                Some(ArchiveFinalizationFailure::UnexpectedException)
            );
            assert!(!finalization.safe_to_continue, "{row}");
            assert!(
                common::archives_in(&root).is_empty(),
                "{row}: nothing is packed"
            );
        } else {
            assert_eq!(result.outcome(), RunOutcome::Succeeded, "{row}");
        }
        assert_eq!(result.asset_attempts().len(), 1, "{row}");
        assert_eq!(result.routing_ledger().unwrap().routed_assets().len(), 1);
        assert_eq!(
            result.phase(RunPhase::ProcessingAssets).unwrap().progress(),
            Some(RunProgress::determinate(1, 1, 0)),
            "{row}"
        );
        assert!(
            result.phase(RunPhase::ArchiveFinalization).is_some(),
            "{row}"
        );
        if !fails {
            assert!(result.archive_finalization().is_some(), "{row}");
        }
        assert_eq!(result.mutation_summaries().len(), 1, "{row}");
        assert_eq!(result.mutation_summaries()[0].committed, 1, "{row}");
        staged.assert_removed();
        assert!(!leftover.exists(), "{row}: the stale sibling was recovered");
        assert_eq!(
            read(&root.join("textures/texture.dds")),
            "committed asset",
            "{row}"
        );
        assert_safety_cleanup_executed(&result, row);
        assert!(result.cleanup_failures().is_empty(), "{row}");
    }
}

/// A fatal Preparing failure stays Failed when cancellation arrives during
/// Safety Cleanup and retains the cancellation observation.
#[test]
fn a_fatal_preparing_failure_stays_failed_when_cleanup_cancels() {
    let token = CancellationToken::new();
    let sink = RecordingSink::with_hook({
        let token = token.clone();
        move |observed| {
            if let Observed::Phase(record) = observed
                && record.phase() == RunPhase::SafetyCleanup
            {
                token.cancel();
            }
        }
    });

    let result = execute_run(&no_work_request(), Some(&sink), None, &token);

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert!(result.cancellation_observed());
    assert_eq!(result.failures().len(), 1);
    assert_eq!(
        result.failures()[0].code,
        RunFailureCode::ConfigurationLoadingFailed
    );
    assert!(result.cleanup_failures().is_empty());
    assert_safety_cleanup_executed(&result, "fatal preparing with cancel during cleanup");
}

/// The work fact one row of the terminal precedence table establishes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum WorkFact {
    Succeeded,
    ContainedFailure,
    UnsafeMutation,
}

/// Full runs exercising one case per Run Outcome confirm the Run Executor
/// feeds Run Evidence into terminal classification and retains every fact:
/// unsafe work is Failed even when cancelled; otherwise cancellation is
/// Cancelled; otherwise a contained or Safety Cleanup failure completes with
/// failures.
#[test]
fn terminal_precedence_classifies_each_outcome_and_keeps_every_fact() {
    use RunOutcome::{Cancelled, CompletedWithFailures, Failed, Succeeded};
    // (fact, cleanup failure, cancelled, outcome)
    let table = [
        (WorkFact::Succeeded, false, false, Succeeded),
        (
            WorkFact::ContainedFailure,
            true,
            false,
            CompletedWithFailures,
        ),
        (WorkFact::ContainedFailure, true, true, Cancelled),
        (WorkFact::UnsafeMutation, true, true, Failed),
    ];
    for (index, (fact, cleanup_fails, cancelled, expected)) in table.into_iter().enumerate() {
        let case = format!("{fact:?}, cleanup failure {cleanup_fails}, cancelled {cancelled}");
        let root = mod_root(&format!("terminal-precedence-{index}"), &["textures/a.dds"]);
        let token = CancellationToken::new();
        let locked = LockedStaged::default();
        let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
            let locked = locked.clone();
            move |path, target| match fact {
                WorkFact::Succeeded => {
                    if cleanup_fails {
                        locked.stage_locked_identical(path, target)?;
                    }
                    Ok(())
                }
                WorkFact::ContainedFailure => {
                    if cleanup_fails {
                        locked.stage_locked_dirty(target)?;
                    }
                    Err(AssetBackendError::Operation("contained".to_owned()))
                }
                WorkFact::UnsafeMutation => {
                    if cleanup_fails {
                        locked.stage_locked_dirty(target)?;
                    }
                    panic!("unknown");
                }
            }
        }));
        let sink = RecordingSink::with_hook({
            let token = token.clone();
            move |observed| {
                if cancelled
                    && matches!(
                        observed,
                        Observed::Phase(record) if record.phase() == RunPhase::SafetyCleanup
                    )
                {
                    token.cancel();
                }
            }
        });

        let result = execute_run(
            &request(
                ExecutionMode::Apply,
                &root,
                &[RequestedWork::NativeTextureOptimization],
            ),
            Some(&sink),
            Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
            &token,
        );

        assert_eq!(result.outcome(), expected, "{case}");
        assert_eq!(result.cancellation_observed(), cancelled, "{case}");
        assert_eq!(
            result.cleanup_failures().len(),
            usize::from(cleanup_fails),
            "{case}"
        );
        if cleanup_fails {
            assert_eq!(
                result.cleanup_failures()[0].code,
                RunFailureCode::TemporaryArtifactCleanupFailed,
                "{case}"
            );
            assert_eq!(result.cleanup_failures()[0].path, locked.path(), "{case}");
        }
        assert_eq!(result.asset_attempts().len(), 1, "{case}");
        assert_eq!(
            result.asset_attempts()[0].result.succeeded(),
            fact == WorkFact::Succeeded,
            "{case}"
        );
        assert!(result.failures().is_empty(), "{case}");
        assert_eq!(
            result.mutation_summaries().len(),
            usize::from(fact == WorkFact::UnsafeMutation),
            "{case}"
        );
    }
}

/// Origin: RunExecutorTests::recoveryFailureStillPerformsSafetyCleanup. A
/// leftover that recovery cannot delete stops the run in Preparing, naming
/// it, keeps its bytes, and Safety Cleanup still runs once.
#[test]
fn a_failed_staging_recovery_still_performs_safety_cleanup() {
    let root = mod_root("recovery-failure", &["textures/a.dds"]);
    let leftover = common::crashed_run_leftover(&root, "textures/a.dds");
    let mut permissions = std::fs::metadata(&leftover).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&leftover, permissions.clone()).unwrap();

    let result = execute(
        &request(ExecutionMode::Apply, &root, &[]),
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );
    // Restored before asserting, so a failing assertion cannot leave a
    // read-only file that blocks the next run from clearing its scratch.
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&leftover, permissions).unwrap();

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.final_phase(), RunPhase::Preparing);
    assert_eq!(
        result.failures()[0].code,
        RunFailureCode::StagingRecoveryFailed
    );
    assert_eq!(result.failures()[0].path, leftover);
    assert_safety_cleanup_executed(&result, "failed staging recovery");
    assert_eq!(read(&leftover), "partial output");
}

/// Origin: RunExecutorTests::activeStagingBlocksUntilItsOwnerExits. Staging
/// another process owns blocks Apply and is untouched; once its owner is
/// gone, the next run recovers it.
#[test]
fn active_staging_blocks_apply_until_its_owner_exits() {
    let root = mod_root("active-until-exit", &["textures/a.dds"]);
    let leftover = common::crashed_run_leftover(&root, "textures/a.dds");
    // Taken first: the owner's lock admits no reader while it is held.
    let before = common::snapshot_tree(&root);
    let owner = cao_winfs::OwnerLock::open_existing(&root.join(".cao-staging/owner.lock")).unwrap();
    let request = request(ExecutionMode::Apply, &root, &[]);

    let blocked = execute(
        &request,
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );
    assert_eq!(blocked.outcome(), RunOutcome::Failed);
    assert_eq!(blocked.failures()[0].code, RunFailureCode::StagingActive);
    drop(owner);
    assert_eq!(common::snapshot_tree(&root), before);

    let recovered = execute(
        &request,
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );
    assert_eq!(
        recovered.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        recovered.failures()
    );
    assert!(!leftover.exists());
}

/// The run keeps the staging lock it took during recovery into Safety Cleanup,
/// so a contending run launched when Safety Cleanup is published fails with
/// StagingActive; once the run finishes and drops its registry, the next run
/// succeeds.
#[test]
fn the_recovery_lock_is_held_through_safety_cleanup() {
    let root = mod_root("lock-through-cleanup", &["textures/a.dds"]);
    let _leftover = common::crashed_run_leftover(&root, "textures/a.dds");
    let request = request(ExecutionMode::Apply, &root, &[]);
    let blocked = Arc::new(Mutex::new(None));
    let sink = RecordingSink::with_hook({
        let (request, blocked) = (request.clone(), Arc::clone(&blocked));
        move |observed| {
            if matches!(
                observed,
                Observed::Phase(record) if record.phase() == RunPhase::SafetyCleanup
            ) {
                let contending = execute(
                    &request,
                    Some(&*test_configuration()),
                    &CancellationToken::new(),
                );
                *blocked.lock().unwrap() = Some(
                    contending
                        .failures()
                        .first()
                        .is_some_and(|failure| failure.code == RunFailureCode::StagingActive),
                );
            }
        }
    });

    let result = execute_run(
        &request,
        Some(&sink),
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    assert_eq!(*blocked.lock().unwrap(), Some(true));
    let next = execute(
        &request,
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );
    assert_eq!(next.outcome(), RunOutcome::Succeeded);
}

/// Origin: RunExecutorTests::verifiedStaleStagingIsRecoveredBeforeWork. Valid
/// leftover staging is recovered during Preparing, before the first work
/// phase is published, and only the control files remain.
#[test]
fn verified_stale_staging_is_recovered_before_the_first_work_phase() {
    let root = mod_root("recovered-before-work", &["textures/a.dds"]);
    let leftover = common::crashed_run_leftover(&root, "textures/a.dds");
    let recovered_first = Arc::new(Mutex::new(None));
    let sink = RecordingSink::with_hook({
        let (leftover, recovered_first) = (leftover.clone(), recovered_first.clone());
        move |observed| {
            if let Observed::Phase(record) = observed
                && record.phase() == RunPhase::DiscoveringArchives
            {
                *recovered_first.lock().unwrap() = Some(!leftover.exists());
            }
        }
    });
    let result = execute_run(
        &request(ExecutionMode::Apply, &root, &[]),
        Some(&sink),
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    assert_eq!(*recovered_first.lock().unwrap(), Some(true));
    assert!(!leftover.exists());
    let staging = root.join(".cao-staging");
    assert!(staging.join("owner.lock").exists());
    assert!(staging.join("ownership.manifest").exists());
    assert_safety_cleanup_executed(&result, "recovered before work");
}

/// Origin: RunExecutorTests::unownedStagingBlocksApplyAndRemainsUntouched.
#[test]
fn an_unowned_staging_directory_blocks_apply_and_is_untouched() {
    let root = scratch_dir("executor/unowned-staging");
    let user = root.join(".cao-staging").join("user.dds");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, "retain me").unwrap();

    let result = execute(
        &request(ExecutionMode::Apply, &root, &[]),
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.final_phase(), RunPhase::Preparing);
    assert_eq!(result.failures().len(), 1);
    assert_eq!(
        result.failures()[0].path,
        canonical(&root.join(".cao-staging"))
    );
    assert!(!result.failures()[0].detail.is_empty());
    assert_safety_cleanup_executed(&result, "unowned staging");
    assert_eq!(read(&user), "retain me");
}

/// Origin: RunExecutorTests::preparingRetainsTheResolvedRootAndPolicy.
/// Preparing loads the requested profile and keeps one canonical Mod Root,
/// the lowercased Archive extension, the execution mode and the ignored mods.
#[test]
fn preparing_retains_the_resolved_root_and_policy() {
    let root = scratch_dir("executor/resolved-root");
    let provider = CallbackConfiguration(Box::new(|request| {
        let identity = request.profile_identity();
        if identity != "test-profile" {
            return Err(Error::ConfigurationLoading(format!(
                "unexpected profile {identity}"
            )));
        }
        Ok(SelectedProfile::new(sse_capabilities(".BSA"))
            .with_conversion_preference(true)
            .with_ignored_mods(vec!["ignored-mod".to_owned()])
            .with_packing_exclusions(vec!["readme.txt".to_owned()]))
    }));
    let request = RunRequest::new(
        "test-profile",
        ExecutionMode::DryRun,
        ModSelection::SingleModRoot(root.join(".")),
        Vec::new(),
    );

    let result = execute(&request, Some(&provider), &CancellationToken::new());

    assert_safety_cleanup_executed(&result, "resolved root");
    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    let preparation = result.preparation().expect("Preparing completed");
    assert_eq!(preparation.mod_roots(), [canonical(&root)]);
    assert_eq!(preparation.policy().archive_extension(), ".bsa");
    assert_eq!(preparation.policy().execution_mode(), ExecutionMode::DryRun);
    let profile = preparation.selected_profile();
    assert!(profile.prefers_conversion());
    assert_eq!(profile.ignored_mods(), ["ignored-mod"]);
    assert_eq!(profile.packing_exclusions(), ["readme.txt"]);
}

/// Spec #614: Preparing hands the provider the run's whole Run Request, so a
/// provider reads the run's profile identity, Mod Selection and Work Choices
/// from the request it is given at load rather than capturing them when it is
/// built.
#[test]
fn the_provider_loads_from_the_runs_run_request() {
    let root = scratch_dir("executor/provider-request");
    let choices = WorkChoices {
        textures: TextureChoices {
            necessary: false,
            compress: true,
            mipmaps: true,
            resize: TextureResizeChoice::Ratio(ResizeRatio::new(2, 4).unwrap()),
        },
        meshes: MeshChoices {
            level: MeshLevel::new(2).unwrap(),
            headparts: false,
            resave: true,
        },
        archive_extraction: SourceCleanup::Remove,
        archive_finalization: ArchiveFinalizationChoices {
            compress: false,
            merge_textures: true,
            ..ArchiveFinalizationChoices::default()
        },
    };
    let request = RunRequest::new(
        "chosen-profile",
        ExecutionMode::DryRun,
        ModSelection::SingleModRoot(root.clone()),
        Vec::new(),
    )
    .with_work_choices(choices);
    let loaded = Arc::new(Mutex::new(Vec::<RunRequest>::new()));
    let recorder = Arc::clone(&loaded);
    let provider = CallbackConfiguration(Box::new(move |request: &RunRequest| {
        recorder.lock().unwrap().push(request.clone());
        Ok(sse_profile())
    }));

    let result = execute(&request, Some(&provider), &CancellationToken::new());

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    let loaded = loaded.lock().unwrap();
    let [given] = loaded.as_slice() else {
        panic!("Preparing loads exactly once: {loaded:?}");
    };
    assert_eq!(given.profile_identity(), "chosen-profile");
    assert_eq!(given.mod_selection(), &ModSelection::SingleModRoot(root));
    assert_eq!(given.work_choices(), &choices);
}

/// Origin: RunExecutorTests::policyConflictsFailPreparing (the ambiguous
/// Archive extension).
#[test]
fn an_ambiguous_archive_extension_fails_preparing_before_any_work_phase() {
    let provider = CallbackConfiguration(Box::new(|_| {
        Ok(SelectedProfile::new(sse_capabilities(".dds")))
    }));

    let result = execute(
        &no_work_request(),
        Some(&provider),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.final_phase(), RunPhase::Preparing);
    let failure = &result.failures()[0];
    assert_eq!(failure.code, RunFailureCode::PolicyConflict);
    assert_eq!(failure.policy_conflicts.len(), 1);
    assert!(matches!(
        failure.policy_conflicts[0],
        PolicyValidationError::AmbiguousArchiveExtension { .. }
    ));
    assert!(result.preparation().is_none());
    let phases: Vec<_> = result.phases().iter().map(RunPhaseRecord::phase).collect();
    assert_eq!(phases, [RunPhase::Preparing, RunPhase::SafetyCleanup]);
    assert_safety_cleanup_executed(&result, "ambiguous archive extension");
}

/// Origin: RunExecutorTests::archivePrecedenceIntentIsRetained. Explicit
/// Archive Precedence is owned by the request, so a caller changing its own
/// list afterwards cannot reach it, and it survives into the preparation.
#[test]
fn explicit_archive_precedence_is_retained_through_preparing() {
    let mut order = vec![PathBuf::from("winner.bsa"), PathBuf::from("shadowed.bsa")];
    let request =
        no_work_request().with_archive_precedence(ArchivePrecedence::ExplicitOrder(order.clone()));
    order.clear();

    let result = execute(
        &request,
        Some(&*test_configuration()),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    assert_eq!(
        result.preparation().unwrap().archive_precedence(),
        &ArchivePrecedence::ExplicitOrder(vec!["winner.bsa".into(), "shadowed.bsa".into()])
    );
    assert_eq!(
        no_work_request().archive_precedence(),
        &ArchivePrecedence::DeterministicDiscovery
    );
}

/// Origin: RunExecutorTests::preparingDoesNotMutateAssetsOrArchives (both
/// modes). Requested work the profile supports none of fails Preparing
/// with a Policy Conflict, and the Assets, Archives and directory listing
/// are untouched, mtimes included.
#[test]
fn a_failed_preparing_mutates_no_asset_or_archive() {
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        let root = mod_root(&format!("preparing-mutates-nothing-{mode:?}"), &[]);
        for name in ["asset.dds", "source.bsa"] {
            std::fs::write(root.join(name), "untouched sentinel").unwrap();
        }
        let modified = |name: &str| {
            std::fs::metadata(root.join(name))
                .unwrap()
                .modified()
                .unwrap()
        };
        let before = (modified("asset.dds"), modified("source.bsa"));
        let unsupporting = unsupporting_configuration();

        let result = execute(
            &request(
                mode,
                &root,
                &[
                    RequestedWork::NativeTextureOptimization,
                    RequestedWork::ArchiveExtraction,
                ],
            ),
            Some(&*unsupporting),
            &CancellationToken::new(),
        );

        assert!(result.preparation().is_none(), "{mode:?}");
        assert_eq!(result.failures()[0].code, RunFailureCode::PolicyConflict);
        assert_eq!((modified("asset.dds"), modified("source.bsa")), before);
        let mut names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["asset.dds", "source.bsa"], "{mode:?}");
        for name in ["asset.dds", "source.bsa"] {
            assert_eq!(read(&root.join(name)), "untouched sentinel");
        }
    }
}

/// Origin: RunExecutorTests::aRunThatStopsEarlyRecordsOnlyThePhasesItTraversed.
/// The run stops in Preparing on a Policy Conflict.
#[test]
fn a_run_stopped_in_preparing_records_only_the_phases_it_traversed() {
    let result = execute(
        &request(
            ExecutionMode::Apply,
            &common::test_mod_root(),
            &[RequestedWork::ArchiveExtraction],
        ),
        Some(&*unsupporting_configuration()),
        &CancellationToken::new(),
    );

    assert_eq!(result.failures()[0].code, RunFailureCode::PolicyConflict);
    assert_eq!(result.final_phase(), RunPhase::Preparing);
    let phases: Vec<_> = result.phases().iter().map(RunPhaseRecord::phase).collect();
    assert_eq!(phases, [RunPhase::Preparing, RunPhase::SafetyCleanup]);
}

/// Origin: RunExecutorTests::determinateProgressStartsAtZeroAgainstAnImmutableTotal
/// and failedAttemptsAdvanceCompletedProgress.
#[test]
fn determinate_progress_starts_at_zero_and_failures_advance_it() {
    let fresh = RunProgress::determinate(7, 0, 0);
    assert_eq!(
        (
            fresh.total(),
            fresh.completed(),
            fresh.succeeded(),
            fresh.failed()
        ),
        (7, 0, 0, 0)
    );
    let advanced = RunProgress::determinate(7, 2, 3);
    assert_eq!(
        (
            advanced.total(),
            advanced.succeeded(),
            advanced.failed(),
            advanced.completed()
        ),
        (7, 2, 3, 5)
    );
}

/// A real Safety Cleanup failure is retained in `cleanup_failures`, is never
/// published as a `RunFailure` event to the observation sink, and remains
/// secondary to cancellation requested when Safety Cleanup is published.
#[test]
fn a_cleanup_failure_is_never_published_as_a_run_failure_and_stays_secondary_to_cancellation() {
    for cancelled in [false, true] {
        let root = mod_root(
            &format!("cleanup-unpublished-{cancelled}"),
            &["textures/a.dds"],
        );
        let locked = LockedStaged::default();
        let toolset = Arc::new(ScriptedToolset::default().with_asset_hook({
            let locked = locked.clone();
            move |path, target| {
                locked.stage_locked_identical(path, target)?;
                Ok(())
            }
        }));
        let token = CancellationToken::new();
        let sink = RecordingSink::with_hook({
            let token = token.clone();
            move |observed| {
                if cancelled
                    && matches!(
                        observed,
                        Observed::Phase(record) if record.phase() == RunPhase::SafetyCleanup
                    )
                {
                    token.cancel();
                }
            }
        });

        let result = execute_run(
            &request(
                ExecutionMode::Apply,
                &root,
                &[RequestedWork::NativeTextureOptimization],
            ),
            Some(&sink),
            Some(&ToolsetConfiguration::sse(toolset)),
            &token,
        );

        let expected = if cancelled {
            RunOutcome::Cancelled
        } else {
            RunOutcome::CompletedWithFailures
        };
        assert_eq!(result.outcome(), expected, "cancelled={cancelled}");
        assert_eq!(result.cleanup_failures().len(), 1, "cancelled={cancelled}");
        assert_eq!(
            result.cleanup_failures()[0].code,
            RunFailureCode::TemporaryArtifactCleanupFailed
        );
        assert_eq!(result.cleanup_failures()[0].path, locked.path());
        assert!(result.failures().is_empty(), "cancelled={cancelled}");
        let published_failures: Vec<_> = sink
            .observed()
            .into_iter()
            .filter(|observed| matches!(observed, Observed::Failure(_)))
            .collect();
        assert!(
            published_failures.is_empty(),
            "cleanup failures are never published as RunFailure events: {published_failures:?}"
        );
    }
}

/// Spec (#493): cancellation at every work milestone. Cancelling as each
/// milestone is reported stops the run at that phase: no later phase is
/// recorded, routing exists only once its pass completed, no Asset is
/// attempted after the milestone, Archive Finalization never runs, and
/// Safety Cleanup still removes what the run staged.
///
/// Each milestone is observed as its phase record reaches the run's sink.
/// The run's one Archive is really extracted, staging its entry under the
/// run's Temporary Ownership, so every row from the definitive pass on proves
/// that staging's removal; the earlier rows stop before anything is staged.
#[test]
fn cancelling_at_each_work_milestone_stops_at_that_phase() {
    let milestones = [
        RunPhase::DiscoveringArchives,
        RunPhase::ExtractingArchives,
        RunPhase::BuildingEffectiveAssetTree,
        RunPhase::ProcessingAssets,
        RunPhase::ArchiveFinalization,
    ];
    for milestone in milestones {
        let root = mod_root(&format!("milestone-{milestone:?}"), &["textures/a.dds"]);
        write_archive(
            &root.join("content.bsa"),
            &[entry("meshes/archived.nif", b"archived")],
        );
        let token = CancellationToken::new();
        let sink = RecordingSink::with_hook({
            let token = token.clone();
            move |observed| {
                if let Observed::Phase(record) = observed
                    && record.phase() == milestone
                {
                    token.cancel();
                }
            }
        });
        let staged = StagedArchiveWork::default();
        // The extracted Mesh is published but never routed for Texture work,
        // so the definitive pass routes only the loose Texture.
        let reader = FakeArchiveReader {
            on_extract: Some(Box::new({
                let (staged, root) = (staged.clone(), root.clone());
                move |_, _| staged.capture(&root)
            })),
            ..FakeArchiveReader::default()
        };
        let toolset = Arc::new(ScriptedToolset {
            reader: Arc::new(reader),
            ..ScriptedToolset::default()
        });

        let result = execute_run(
            &request(
                ExecutionMode::Apply,
                &root,
                &[
                    RequestedWork::NativeTextureOptimization,
                    RequestedWork::ArchiveExtraction,
                ],
            ),
            Some(&sink),
            Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
            &token,
        );

        assert_eq!(result.outcome(), RunOutcome::Cancelled, "{milestone:?}");
        assert!(result.cancellation_observed(), "{milestone:?}");
        assert_eq!(result.final_phase(), milestone, "{milestone:?}");
        let last_work_phase = result.phases()[result.phases().len() - 2].phase();
        assert_eq!(last_work_phase, milestone, "{milestone:?}: nothing later");
        assert_eq!(
            result.routing_ledger().is_some(),
            milestone >= RunPhase::ProcessingAssets,
            "{milestone:?}"
        );
        // Only Archive Finalization follows the Asset attempts.
        assert_eq!(
            toolset.attempted().len(),
            usize::from(milestone == RunPhase::ArchiveFinalization),
            "{milestone:?}"
        );
        // Only the definitive pass and later follow extraction.
        let extracted = milestone >= RunPhase::BuildingEffectiveAssetTree;
        let attempts = result.archive_extraction_attempts();
        assert_eq!(attempts.len(), usize::from(extracted), "{milestone:?}");
        assert!(
            attempts
                .iter()
                .all(|attempt| attempt.outcome.mutation() == MutationState::Committed),
            "{milestone:?}: {attempts:?}"
        );
        assert_eq!(
            root.join("meshes/archived.nif").exists(),
            extracted,
            "{milestone:?}"
        );
        assert_eq!(
            root.join("content.bsa.bak").exists(),
            extracted,
            "{milestone:?}: an extracted source is backed up"
        );
        assert!(result.archive_finalization().is_none(), "{milestone:?}");
        assert!(result.failures().is_empty(), "{milestone:?}");
        assert_safety_cleanup_executed(&result, &format!("{milestone:?}"));
        if extracted {
            staged.assert_removed();
        } else {
            assert!(staged.is_empty(), "{milestone:?}");
        }
        assert_eq!(read(&root.join("textures/a.dds")), "textures/a.dds");
    }
}
