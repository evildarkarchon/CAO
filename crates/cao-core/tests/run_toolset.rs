//! The Run Executor driven through a Run Toolset: the configuration provider
//! returns the run's Asset backend factory and Archive seams beside its
//! Selected Profile, and the executor runs every work phase itself, with core's
//! own Asset processing, Archive extraction, and Archive Finalization behind
//! the Toolset.
//!
//! These scenarios prove the Toolset path at the executor's interface,
//! including that each panic is contained once, by the module that owns its
//! rule.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cao_archive_rules::{ArchiveRules, Game};
use cao_core::Error;
use cao_core::execution::{
    AssetBackendError, AssetExecutionBackend, AssetExecutionFailure, AssetExecutionResult,
    ExecutionTarget, LoadFailure, MutationState,
};
use cao_core::routing::{
    AssetOperations, ExecutionMode, MeshVariant, RequestedWork, RoutedAsset, TextureVariant,
};
use cao_core::run::{
    ArchiveExtractionFailure, ArchiveFinalizationFailure, ArchiveFinalizationMutationKind,
    ArchiveSeams, AssetBackendFactory, BackendCreation, BackendCreationError, CancellationToken,
    ModSelection, OptimizationRunResult, RunConfigurationProvider, RunDiagnostic,
    RunDiagnosticCode, RunOutcome, RunPhase, RunPhaseRecord, RunPhaseStatus, RunRequest,
    RunToolset, SelectedProfile,
};
use cao_core::test_support::{
    CallbackConfiguration, FakeArchiveReader, FakeArchiveWriter, FakeBackendFactory,
    FakeVolumeProbe, FixedConfiguration, Observed, RecordingSink, ScriptedToolset,
    ToolsetConfiguration, entry, execute_run, sse_profile, write_archive,
};
use common::{canonical, request, scratch_dir, snapshot_tree, write_tree};

/// Executes `request` through `configuration`, observing every fact through
/// `sink`.
fn execute(
    request: &RunRequest,
    configuration: &ToolsetConfiguration,
    sink: &RecordingSink,
    stop: &CancellationToken,
) -> OptimizationRunResult {
    execute_run(request, Some(sink), Some(configuration), stop)
}

#[test]
fn an_apply_run_through_a_toolset_traverses_every_phase_and_succeeds() {
    let root = scratch_dir("toolset-apply-success");
    write_tree(&root, &["textures/a.dds", "textures/b.dds"]);
    let toolset = Arc::new(ScriptedToolset::default().with_asset_hook(|_, target| {
        if let Some(staged) = target.stage()? {
            std::fs::write(staged, b"committed").unwrap();
        }
        Ok(())
    }));
    let configuration = ToolsetConfiguration::sse(Arc::clone(&toolset));
    let sink = RecordingSink::default();

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        &configuration,
        &sink,
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    assert_eq!(sink.phase_order(), RunPhase::SEQUENCE);
    assert_eq!(result.asset_attempts().len(), 2);
    assert!(result.asset_attempts().iter().all(|attempt| {
        attempt.result.succeeded() && attempt.result.mutation_state() == MutationState::Committed
    }));
    assert_eq!(
        std::fs::read(root.join("textures/a.dds")).unwrap(),
        b"committed"
    );
    assert_eq!(
        std::fs::read(root.join("textures/b.dds")).unwrap(),
        b"committed"
    );
    assert_eq!(toolset.attempted().len(), 2);
    assert_eq!(
        result
            .phase(RunPhase::ArchiveFinalization)
            .map(|record| record.status()),
        Some(RunPhaseStatus::Executed)
    );
    // Without Archive creation, the real phase only prunes, and this tree
    // has no empty directory to prune.
    let finalization = result.archive_finalization().unwrap();
    assert!(finalization.attempts.is_empty(), "{finalization:?}");
    assert!(finalization.mutations.is_empty(), "{finalization:?}");
    assert!(toolset.writer.writes().is_empty());
}

/// Every Optimization Run has a Run Toolset: a test provider given no script
/// returns a default scripted one, as production always returns its own, so
/// requested work runs and every Asset attempt succeeds. Its Archive work is
/// core's own, so Apply runs the real Archive Finalization.
#[test]
fn an_unscripted_provider_runs_requested_work_through_a_default_toolset() {
    let providers: [(&str, Box<dyn RunConfigurationProvider>); 3] = [
        (
            "toolset",
            Box::new(ToolsetConfiguration::sse(Arc::new(
                ScriptedToolset::default(),
            ))),
        ),
        (
            "fixed",
            Box::new(FixedConfiguration {
                profile: sse_profile(),
                loads: AtomicUsize::new(0),
            }),
        ),
        (
            "callback",
            Box::new(CallbackConfiguration(Box::new(|_| Ok(sse_profile())))),
        ),
    ];
    for (name, provider) in providers {
        let root = scratch_dir(&format!("toolset-default-{name}"));
        write_tree(&root, &["textures/a.dds"]);
        std::fs::create_dir(root.join("empty")).unwrap();

        let result = execute_run(
            &request(
                ExecutionMode::Apply,
                &root,
                &[RequestedWork::NativeTextureOptimization],
            ),
            None,
            Some(&*provider),
            &CancellationToken::new(),
        );

        assert_eq!(
            result.outcome(),
            RunOutcome::Succeeded,
            "{name}: {:?}",
            result.failures()
        );
        assert!(result.preparation().is_some(), "{name}");
        assert_eq!(result.asset_attempts().len(), 1, "{name}");
        let finalization = result.archive_finalization().unwrap();
        assert_eq!(
            finalization
                .mutations
                .iter()
                .map(|mutation| (mutation.kind, mutation.count))
                .collect::<Vec<_>>(),
            [(ArchiveFinalizationMutationKind::EmptyDirectoryPruning, 1)],
            "{name}"
        );
        assert!(!root.join("empty").exists(), "{name}: pruned");
        assert_eq!(
            result.phases().last().map(RunPhaseRecord::phase),
            Some(RunPhase::SafetyCleanup),
            "{name}"
        );
    }
}

#[test]
fn a_dry_run_through_a_toolset_never_extracts_or_finalizes() {
    let root = canonical(&scratch_dir("toolset-dry-run"));
    write_archive(
        &root.join("content.bsa"),
        &[entry("textures/archived.dds", b"archived")],
    );
    write_tree(&root, &["textures/loose.dds"]);
    std::fs::create_dir(root.join("empty")).unwrap();
    let toolset = Arc::new(ScriptedToolset::default());
    let sink = RecordingSink::default();
    let before = snapshot_tree(&root);

    let result = execute(
        &request(
            ExecutionMode::DryRun,
            &root,
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveExtraction,
                RequestedWork::ArchiveCreation,
            ],
        ),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &sink,
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    // A Dry Run reads the manifest to plan the extraction, then attempts
    // nothing: the reader's extraction seam is never reached.
    assert_eq!(
        *toolset.reader.listed.lock().unwrap(),
        [root.join("content.bsa")]
    );
    assert!(result.archive_extraction_attempts().is_empty());
    let [planned] = result.planned_archive_work().extractions() else {
        panic!("one planned extraction expected");
    };
    assert_eq!(planned.archive_path, root.join("content.bsa"));
    assert_eq!(
        result.phase(RunPhase::ExtractingArchives).unwrap().status(),
        RunPhaseStatus::Planned
    );
    assert!(!root.join("textures/archived.dds").exists());
    assert!(root.join("content.bsa").exists(), "nothing is extracted");
    assert_eq!(
        toolset.attempted(),
        [root.join("textures").join("loose.dds")]
    );

    // Archive Finalization plans its outputs in-process using Archive Rules
    // and stops: it never writes, commits, maintains a Loading Plugin or
    // prunes.
    assert!(result.archive_finalization().is_none());
    assert_eq!(
        result.phase(RunPhase::ArchiveFinalization),
        Some(&RunPhaseRecord::planned(RunPhase::ArchiveFinalization))
    );
    let [output] = result.planned_archive_work().outputs() else {
        panic!("one planned output: {:?}", result.planned_archive_work());
    };
    assert_eq!(output.file_count, 1, "only the loose Texture: {output:?}");
    assert!(toolset.writer.writes().is_empty(), "nothing is packed");
    assert!(root.join("empty").exists(), "nothing is pruned");
    assert_eq!(
        snapshot_tree(&root),
        before,
        "no Loading Plugin is created and no source is removed"
    );
}

#[test]
fn an_apply_run_extracts_archives_through_the_toolset_before_routing() {
    let root = canonical(&scratch_dir("toolset-extracts"));
    write_archive(
        &root.join("content.bsa"),
        &[entry("textures/extracted.dds", b"extracted")],
    );
    write_tree(&root, &["textures/loose.dds"]);
    let toolset = Arc::new(ScriptedToolset::default());

    let result = execute(
        &archives_and_textures(ExecutionMode::Apply, &root),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &RecordingSink::default(),
        &CancellationToken::new(),
    );

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    let [extraction] = result.archive_extraction_attempts() else {
        panic!("one extraction attempt");
    };
    assert_eq!(extraction.archive_path, root.join("content.bsa"));
    assert_eq!(extraction.mod_root, root);
    assert_eq!(extraction.outcome.mutation(), MutationState::Committed);
    assert!(
        root.join("content.bsa.bak").exists(),
        "the source is backed up"
    );
    let mut attempted = toolset.attempted();
    attempted.sort();
    assert_eq!(
        attempted,
        [
            root.join("textures").join("extracted.dds"),
            root.join("textures").join("loose.dds"),
        ]
    );
}

/// Archive extraction is the only layer that contains a panic of the
/// Archive reader: one while staging, before anything is published, is a
/// failed extraction attempt with no mutation that is safe to continue. The
/// source is kept, the run goes on to the Loose Assets and Archive
/// Finalization, and no Run Failure is recorded.
#[test]
fn a_reader_panicking_while_staging_is_a_safe_failed_extraction() {
    let root = canonical(&scratch_dir("toolset-extraction-panic"));
    let source = root.join("content.bsa");
    write_archive(&source, &[entry("textures/extracted.dds", b"extracted")]);
    write_tree(&root, &["textures/loose.dds"]);
    let toolset = Arc::new(ScriptedToolset {
        reader: Arc::new(FakeArchiveReader {
            on_extract: Some(Box::new(|_, _| panic!("the archive library panicked"))),
            ..FakeArchiveReader::default()
        }),
        ..ScriptedToolset::default()
    });

    let result = execute(
        &archives_and_textures(ExecutionMode::Apply, &root),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &RecordingSink::default(),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    assert!(
        result.failures().is_empty(),
        "contained by Archive extraction"
    );
    let [attempt] = result.archive_extraction_attempts() else {
        panic!("one extraction attempt");
    };
    assert_eq!(
        attempt.outcome.failure_category(),
        Some(ArchiveExtractionFailure::ExtractionFailed)
    );
    assert_eq!(attempt.outcome.mutation(), MutationState::None);
    assert!(attempt.safe_to_continue());
    assert!(
        attempt
            .outcome
            .failure()
            .expect("an Operation Failure")
            .detail()
            .contains("the archive library panicked")
    );
    assert!(source.exists(), "a failed extraction keeps its source");
    assert!(!root.join("textures/extracted.dds").exists());
    assert_eq!(
        toolset.attempted(),
        [root.join("textures").join("loose.dds")]
    );
    assert!(result.archive_finalization().is_some());
}

/// Core's real extraction leaves unknown mutation when its merge fails after
/// the first entry was published: a file takes the place of a folder an
/// entry needs once preflight has passed. The run is Failed before any Asset
/// is attempted or Archive Finalization runs, and the source is kept.
#[test]
fn an_extraction_left_partial_is_unknown_mutation_that_stops_the_run() {
    let root = canonical(&scratch_dir("toolset-extraction-partial"));
    let source = root.join("content.bsa");
    write_archive(
        &source,
        &[entry("a.dds", b"published"), entry("z/b.dds", b"blocked")],
    );
    write_tree(&root, &["textures/loose.dds"]);
    let obstruction = root.join("z");
    let reader = FakeArchiveReader {
        on_extract: Some(Box::new({
            let obstruction = obstruction.clone();
            move |_, _| {
                if !obstruction.exists() {
                    std::fs::write(&obstruction, "obstruction").unwrap();
                }
            }
        })),
        ..FakeArchiveReader::default()
    };
    let toolset = Arc::new(ScriptedToolset {
        reader: Arc::new(reader),
        ..ScriptedToolset::default()
    });

    let result = execute(
        &archives_and_textures(ExecutionMode::Apply, &root),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &RecordingSink::default(),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    let [attempt] = result.archive_extraction_attempts() else {
        panic!("one extraction attempt");
    };
    assert_eq!(
        attempt.outcome.failure_category(),
        Some(ArchiveExtractionFailure::MergeFailed)
    );
    assert_eq!(attempt.outcome.mutation(), MutationState::PartialOrUnknown);
    assert!(!attempt.safe_to_continue());
    assert!(
        result.failures().is_empty(),
        "contained by Archive extraction"
    );
    assert!(toolset.attempted().is_empty(), "no Asset is attempted");
    assert!(result.archive_finalization().is_none());
    assert_eq!(std::fs::read(root.join("a.dds")).unwrap(), b"published");
    assert!(source.exists(), "a failed merge keeps its source");
    assert!(!root.join("content.bsa.bak").exists());
}

#[test]
fn a_backend_panic_is_an_unsafe_operation_failure() {
    let root = scratch_dir("toolset-asset-panic");
    write_tree(&root, &["textures/a.dds", "textures/b.dds"]);
    let toolset =
        Arc::new(ScriptedToolset::default().with_asset_hook(|_, _| panic!("the backend panicked")));

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &RecordingSink::default(),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    let [attempt] = result.asset_attempts() else {
        panic!("an unsafe attempt stops every later one");
    };
    assert_eq!(
        attempt.result.failure(),
        Some(AssetExecutionFailure::BackendException)
    );
    assert_eq!(
        attempt.result.mutation_state(),
        MutationState::PartialOrUnknown
    );
    assert!(!attempt.result.safe_to_continue());
    assert!(result.failures().is_empty(), "contained by BoundToolset");
    assert!(
        result.archive_finalization().is_none(),
        "unsafe work never reaches Archive Finalization"
    );
}

#[test]
fn a_fake_backend_runs_behind_the_run_toolset() {
    let root = scratch_dir("toolset-fake-backend");
    write_tree(&root, &["textures/a.dds", "textures/unloadable.dds"]);
    let diagnostic = RunDiagnostic::new(
        RunDiagnosticCode::PluginUnreadable,
        RunPhase::ProcessingAssets,
        "an unreadable plugin",
    );
    let factory = FakeBackendFactory {
        diagnostics: vec![diagnostic.clone()],
        ..FakeBackendFactory::default()
    };
    let creations = Arc::clone(&factory.creations);
    let toolset = Arc::new(ScriptedToolset::default().with_backend(factory));
    let sink = RecordingSink::default();

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &sink,
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    assert_eq!(creations.load(Ordering::SeqCst), 1, "one backend per run");
    assert_eq!(result.diagnostics(), std::slice::from_ref(&diagnostic));
    assert!(sink.observed().contains(&Observed::Diagnostic(diagnostic)));
    assert!(
        root.join("textures/unloadable.dds.caobad").exists(),
        "a failed load is quarantined"
    );
}

/// Archive Finalization is the only layer that contains a panic of the
/// Archive writer: here it panics after writing the second of two outputs.
/// That output attempt is an Unexpected Exception that forbids continuation,
/// while the first, already committed, is kept. The run is Failed with no
/// Run Failure, and the panicked output is never published.
#[test]
fn a_writer_panic_is_an_unexpected_exception_keeping_earlier_attempts() {
    let parent = canonical(&scratch_dir("toolset-finalization-panic"));
    let (first, second) = (parent.join("mod-a"), parent.join("mod-b"));
    write_tree(&first, &["textures/a.dds"]);
    write_tree(&second, &["textures/b.dds"]);
    let toolset = Arc::new(ScriptedToolset {
        writer: Arc::new(FakeArchiveWriter::panicking_after_write_beyond(1)),
        ..ScriptedToolset::default()
    });

    let result = execute_run(
        &RunRequest::new(
            "SkyrimSE",
            ExecutionMode::Apply,
            ModSelection::ChildModRoots(parent.clone()),
            vec![
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveCreation,
            ],
        ),
        None,
        Some(&ToolsetConfiguration::sse(Arc::clone(&toolset))),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert!(result.failures().is_empty(), "contained by the phase");
    let finalization = result.archive_finalization().unwrap();
    let [kept, panicked] = finalization.attempts.as_slice() else {
        panic!("two output attempts: {finalization:?}");
    };
    assert!(kept.succeeded(), "{:?}", kept.outcome);
    assert_eq!(kept.outcome.mutation(), MutationState::Committed);
    let failure = panicked.outcome.failure().expect("an Operation Failure");
    assert_eq!(
        failure.category(),
        ArchiveFinalizationFailure::UnexpectedException
    );
    assert_eq!(failure.detail(), "the archive writer panicked");
    assert!(!panicked.safe_to_continue());
    assert_eq!(panicked.outcome.mutation(), MutationState::None);
    assert!(!finalization.safe_to_continue);
    assert!(!panicked.archive_path.exists(), "nothing is published");
    assert!(second.join("textures/b.dds").exists());
}

#[test]
fn a_sink_observer_can_cancel_once_the_extraction_phase_is_recorded() {
    let root = canonical(&scratch_dir("toolset-cancel-at-extraction"));
    write_archive(
        &root.join("content.bsa"),
        &[entry("textures/extracted.dds", b"extracted")],
    );
    let toolset = Arc::new(ScriptedToolset::default());
    let stop = CancellationToken::new();
    let token = stop.clone();
    let sink = RecordingSink::with_hook(move |observation| {
        if let Observed::Phase(record) = observation
            && record.phase() == RunPhase::ExtractingArchives
        {
            token.cancel();
        }
    });

    let result = execute(
        &archives_and_textures(ExecutionMode::Apply, &root),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &sink,
        &stop,
    );

    assert_eq!(result.outcome(), RunOutcome::Cancelled);
    assert!(result.archive_extraction_attempts().is_empty());
    assert!(root.join("content.bsa").exists(), "nothing is extracted");
    assert!(!root.join("textures").exists(), "no entry is published");
    assert!(result.archive_finalization().is_none());
    assert!(toolset.writer.writes().is_empty());
}

/// A scripted run's Toolset is built through the production constructor:
/// extraction backs its source up, as the production default cleanup does,
/// and the real Archive Finalization packs the extracted and Loose Assets
/// through the scripted fake writer.
#[test]
fn an_apply_run_extracts_and_finalizes_for_real() {
    let root = canonical(&scratch_dir("toolset-core-archive-work"));
    write_archive(
        &root.join("content.bsa"),
        &[entry("meshes/extracted.nif", b"extracted")],
    );
    write_tree(&root, &["textures/loose.dds"]);
    let toolset = Arc::new(ScriptedToolset::default());

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::ArchiveExtraction,
                RequestedWork::ArchiveCreation,
            ],
        ),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &RecordingSink::default(),
        &CancellationToken::new(),
    );

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    let [extraction] = result.archive_extraction_attempts() else {
        panic!("one extraction attempt");
    };
    assert_eq!(extraction.outcome.mutation(), MutationState::Committed);
    assert!(
        root.join("content.bsa.bak").exists(),
        "the source is backed up, as the production default cleanup does"
    );
    let finalization = result.archive_finalization().unwrap();
    assert_eq!(finalization.failure, None);
    assert!(!finalization.attempts.is_empty(), "{finalization:?}");
    assert!(
        finalization
            .attempts
            .iter()
            .all(|attempt| attempt.succeeded())
    );
    let mut packed: Vec<_> = toolset
        .writer
        .writes()
        .into_iter()
        .flat_map(|write| write.names)
        .collect();
    packed.sort();
    assert!(
        packed.contains(&"meshes/extracted.nif".to_owned()),
        "{packed:?}"
    );
    assert!(
        packed.contains(&"textures/loose.dds".to_owned()),
        "{packed:?}"
    );
}

#[test]
fn an_asset_hook_drives_every_asset_kind_through_the_asset_executor() {
    let root = canonical(&scratch_dir("toolset-asset-hook"));
    write_tree(
        &root,
        &[
            "textures/corrupt.dds",
            "textures/ok.dds",
            "meshes/actor.nif",
            "meshes/animations/walk.hkx",
        ],
    );
    let toolset = Arc::new(ScriptedToolset::default().with_asset_hook(|path, target| {
        if path.ends_with("corrupt.dds") {
            return Err(AssetBackendError::Load(LoadFailure::Undecodable(
                "bad dds".to_owned(),
            )));
        }
        if let Some(staged) = target.stage()? {
            std::fs::write(staged, b"optimized").unwrap();
        }
        Ok(())
    }));

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[
                RequestedWork::NativeTextureOptimization,
                RequestedWork::StandardMeshOptimization,
                RequestedWork::AnimationOptimization,
            ],
        ),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &RecordingSink::default(),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    assert_eq!(
        toolset.attempted(),
        [
            root.join("textures").join("corrupt.dds"),
            root.join("textures").join("ok.dds"),
            root.join("meshes").join("actor.nif"),
            root.join("meshes").join("animations").join("walk.hkx"),
        ]
    );
    assert_eq!(result.asset_attempts().len(), 4);

    let corrupt = &result.asset_attempts()[0];
    assert_eq!(
        corrupt.result.failure(),
        Some(AssetExecutionFailure::LoadFailed)
    );
    assert_eq!(corrupt.result.operation(), "load_texture");
    assert_eq!(corrupt.result.service_detail(), "bad dds");
    assert_eq!(corrupt.result.mutation_state(), MutationState::Committed);
    assert!(corrupt.result.safe_to_continue());
    assert!(!root.join("textures/corrupt.dds").exists());
    assert!(root.join("textures/corrupt.dds.caobad").exists());

    for (attempt, rel) in result.asset_attempts()[1..].iter().zip([
        "textures/ok.dds",
        "meshes/actor.nif",
        "meshes/animations/walk.hkx",
    ]) {
        assert!(attempt.result.succeeded(), "{rel}: {:?}", attempt.result);
        assert_eq!(
            attempt.result.mutation_state(),
            MutationState::Committed,
            "{rel}"
        );
        assert_eq!(
            std::fs::read(root.join(rel)).unwrap(),
            b"optimized",
            "{rel}"
        );
    }
}

#[test]
fn an_asset_hook_honors_cancelling_at_attempt() {
    let root = canonical(&scratch_dir("toolset-asset-hook-cancel"));
    write_tree(&root, &["textures/a.dds", "textures/b.dds"]);
    let toolset = Arc::new(
        ScriptedToolset::default()
            .cancelling_at_attempt(1)
            .with_asset_hook(|_, target| {
                if let Some(staged) = target.stage()? {
                    std::fs::write(staged, b"committed").unwrap();
                }
                Ok(())
            }),
    );

    let result = execute(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        &ToolsetConfiguration::sse(Arc::clone(&toolset)),
        &RecordingSink::default(),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::Cancelled);
    assert!(result.cancellation_observed());
    assert_eq!(toolset.attempted(), [root.join("textures").join("a.dds")]);
    assert_eq!(result.asset_attempts().len(), 1);
    assert!(result.asset_attempts()[0].result.succeeded());
    assert_eq!(
        result.asset_attempts()[0].result.mutation_state(),
        MutationState::Committed
    );
    assert_eq!(
        std::fs::read(root.join("textures/a.dds")).unwrap(),
        b"committed"
    );
    assert!(result.archive_finalization().is_none());
}

/// Direct `RunToolset::new` accepts an object-safe `Box<dyn AssetBackendFactory>`
/// without an intermediate adapter, lazily creates the backend once, retains
/// creation diagnostics, and runs Quarantine after `attempt_finished`.
#[test]
fn run_toolset_accepts_an_object_safe_backend_factory_directly() {
    struct DirectFactoryProvider {
        factory: FakeBackendFactory,
    }

    impl RunConfigurationProvider for DirectFactoryProvider {
        fn load(&self, _request: &RunRequest) -> Result<(SelectedProfile, RunToolset), Error> {
            let factory: Box<dyn AssetBackendFactory> = Box::new(self.factory.clone());
            let seams = ArchiveSeams {
                reader: Arc::new(FakeArchiveReader::default()),
                volume_probe: Arc::new(FakeVolumeProbe::default()),
                writer: Arc::new(FakeArchiveWriter::default()),
            };
            Ok((
                sse_profile(),
                RunToolset::new(factory, seams, ArchiveRules::for_profile(Game::Sse, None)),
            ))
        }
    }

    let root = scratch_dir("toolset-direct-factory");
    write_tree(&root, &["textures/a.dds", "textures/unloadable.dds"]);
    let diagnostic = RunDiagnostic::new(
        RunDiagnosticCode::PluginUnreadable,
        RunPhase::ProcessingAssets,
        "an unreadable plugin",
    );
    let factory = FakeBackendFactory {
        diagnostics: vec![diagnostic.clone()],
        ..FakeBackendFactory::default()
    };
    let creations = Arc::clone(&factory.creations);
    let provider = DirectFactoryProvider { factory };
    let sink = RecordingSink::default();

    let result = execute_run(
        &request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        Some(&sink),
        Some(&provider),
        &CancellationToken::new(),
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    assert_eq!(creations.load(Ordering::SeqCst), 1);
    assert_eq!(result.diagnostics(), std::slice::from_ref(&diagnostic));
    assert!(sink.observed().contains(&Observed::Diagnostic(diagnostic)));
    assert!(root.join("textures/unloadable.dds.caobad").exists());
}

/// Panics inside `AssetBackendFactory::create` or
/// `AssetExecutionBackend::attempt_finished` are contained by the Run Toolset
/// as unsafe `BackendException` Operation Failures with `PartialOrUnknown`
/// mutation, stopping later attempts and Archive Finalization.
#[test]
fn factory_and_attempt_finished_panics_are_contained_as_unsafe_backend_exceptions() {
    struct PanickingFactory;

    impl AssetBackendFactory for PanickingFactory {
        fn create(
            &mut self,
            _stop: &CancellationToken,
        ) -> Result<BackendCreation, BackendCreationError> {
            panic!("factory create panicked");
        }
    }

    struct PanickingFinishedBackend;

    impl AssetExecutionBackend for PanickingFinishedBackend {
        fn optimize_texture(
            &mut self,
            _path: &Path,
            _variant: TextureVariant,
            _operations: AssetOperations,
            _target: &mut ExecutionTarget<'_>,
        ) -> Result<(), AssetBackendError> {
            Ok(())
        }

        fn optimize_mesh(
            &mut self,
            _path: &Path,
            _variant: MeshVariant,
            _operations: AssetOperations,
            _mod_root: &Path,
            _target: &mut ExecutionTarget<'_>,
        ) -> Result<(), AssetBackendError> {
            Ok(())
        }

        fn optimize_animation(
            &mut self,
            _path: &Path,
            _target: &mut ExecutionTarget<'_>,
        ) -> Result<(), AssetBackendError> {
            Ok(())
        }

        fn attempt_finished(&mut self, _asset: &RoutedAsset, _result: &AssetExecutionResult) {
            panic!("attempt_finished panicked");
        }
    }

    struct PanickingFinishedFactory;

    impl AssetBackendFactory for PanickingFinishedFactory {
        fn create(
            &mut self,
            _stop: &CancellationToken,
        ) -> Result<BackendCreation, BackendCreationError> {
            Ok(BackendCreation::Created {
                backend: Box::new(PanickingFinishedBackend),
                diagnostics: Vec::new(),
            })
        }
    }

    for (row, expected_message, toolset) in [
        (
            "factory create",
            "factory create panicked",
            Arc::new(ScriptedToolset::default().with_backend_factory(|| PanickingFactory)),
        ),
        (
            "attempt_finished",
            "attempt_finished panicked",
            Arc::new(ScriptedToolset::default().with_backend_factory(|| PanickingFinishedFactory)),
        ),
    ] {
        let root = canonical(&scratch_dir(&format!(
            "toolset-panic-{}",
            row.replace(' ', "-")
        )));
        write_tree(&root, &["textures/a.dds", "textures/b.dds"]);

        let result = execute(
            &request(
                ExecutionMode::Apply,
                &root,
                &[RequestedWork::NativeTextureOptimization],
            ),
            &ToolsetConfiguration::sse(Arc::clone(&toolset)),
            &RecordingSink::default(),
            &CancellationToken::new(),
        );

        assert_eq!(result.outcome(), RunOutcome::Failed, "{row}");
        assert!(result.failures().is_empty(), "{row}: contained as attempt");
        assert!(result.archive_finalization().is_none(), "{row}");
        let [attempt] = result.asset_attempts() else {
            panic!(
                "{row}: expected one attempt, got {:?}",
                result.asset_attempts()
            );
        };
        assert_eq!(
            attempt.result.failure(),
            Some(AssetExecutionFailure::BackendException),
            "{row}"
        );
        assert_eq!(
            attempt.result.mutation_state(),
            MutationState::PartialOrUnknown,
            "{row}"
        );
        assert!(!attempt.result.safe_to_continue(), "{row}");
        assert_eq!(
            attempt.result.affected_path(),
            root.join("textures").join("a.dds"),
            "{row}"
        );
        assert_eq!(attempt.result.message(), expected_message, "{row}");
    }
}

/// The Apply or Dry Run request over native Textures and Archive extraction
/// for `root`.
fn archives_and_textures(mode: ExecutionMode, root: &Path) -> RunRequest {
    request(
        mode,
        root,
        &[
            RequestedWork::NativeTextureOptimization,
            RequestedWork::ArchiveExtraction,
        ],
    )
}
