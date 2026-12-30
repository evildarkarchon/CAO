//! Asset execution scenarios over real Mod Roots under the target directory.
//!
//! Every scenario drives the real [`RunExecutor`] through the
//! [`AssetBackendFactory`] and [`AssetExecutionBackend`] seams, using either
//! [`HookBackend`] (via [`SharedBackend`]) or [`FakeBackendFactory`] from
//! `cao_core::test_support`. Observable behavior — staged publication,
//! conversion source removal, idempotency, ineligibility, Quarantine, lazy
//! backend creation, diagnostics retention, panic containment, and Safety
//! Cleanup — is asserted through Run Evidence, [`RecordingSink`], and the
//! filesystem.

mod common;

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cao_core::execution::{
    AssetBackendError, AssetExecutionBackend, AssetExecutionFailure, AssetExecutionResult,
    ExecutionFailureCategory, ExecutionTarget, LoadFailure, MutationState,
};
use cao_core::routing::{
    AssetOperation, AssetOperations, ExecutionMode, MeshVariant, OptimizerTarget, RequestedWork,
    RoutedAsset, TextureVariant,
};
use cao_core::run::{
    AssetBackendFactory, BackendCreation, BackendCreationError, CancellationToken,
    OptimizationRunResult, RunDiagnostic, RunDiagnosticCode, RunExecutor, RunFailureCode,
    RunObservationSink, RunOutcome, RunPhase, RunServices, create_run_id, is_staging_name,
};
use cao_core::test_support::{FakeBackendFactory, Observed, RecordingSink, ScriptedToolset};
use cao_winfs::{Access, Open, Share};
use common::{canonical, converting_configuration, junction, scratch_dir, toolset_configuration};

/// A fresh canonical Mod Root.
fn mod_root(name: &str) -> PathBuf {
    canonical(&scratch_dir(&format!("asset-execution/{name}")))
}

/// Writes `contents` at `path`, creating its parents.
fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// The names directly inside `directory`, sorted.
fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Asserts `staged` was a staging sibling of `destination`: in its folder and
/// in the reserved namespace.
fn assert_sibling(staged: &Path, destination: &Path) {
    assert_eq!(
        staged.parent(),
        destination.parent(),
        "{}",
        staged.display()
    );
    assert!(
        is_staging_name(staged.file_name().unwrap()),
        "{}",
        staged.display()
    );
    assert_ne!(staged, destination);
}

/// How many registrations `root`'s ownership manifest declares: its fourth
/// line.
fn registered(root: &Path) -> usize {
    std::fs::read_to_string(root.join(".cao-staging").join("ownership.manifest"))
        .unwrap()
        .lines()
        .nth(3)
        .unwrap()
        .parse()
        .unwrap()
}

/// A second hard link to `path`, beside its Mod Root rather than in it, as a
/// hardlink-deploying mod manager leaves one in its own store.
fn hard_link_elsewhere(path: &Path, root: &Path) -> PathBuf {
    let alias = root.with_file_name(format!(
        "{}-store-{}",
        root.file_name().unwrap().to_string_lossy(),
        path.file_name().unwrap().to_string_lossy()
    ));
    // A leftover from an earlier run would make hard_link fail.
    let _ = std::fs::remove_file(&alias);
    std::fs::hard_link(path, &alias).unwrap();
    alias
}

/// Occupies the staging manifest's fixed scratch name, so the next ownership
/// release fails after its destination has already been published.
fn block_release(root: &Path) -> bool {
    std::fs::write(
        root.join(".cao-staging").join("ownership.manifest.next"),
        "occupied scratch",
    )
    .is_ok()
}

/// Scripted outcome for an optimization, maintenance, or evaluation step.
#[derive(Clone)]
enum HookOutcome {
    Changed,
    Unchanged,
    Failed(String),
}

impl HookOutcome {
    fn failed(detail: impl Into<String>) -> Self {
        Self::Failed(detail.into())
    }
}

type LoadHook = Box<dyn FnMut(&Path) -> Result<(), LoadFailure> + Send>;
/// Returns whether the save succeeded; a failure carries [`SAVE_DETAIL`].
type SaveHook = Box<dyn FnMut(&Path) -> bool + Send>;
/// Scripted Animation conversion step, invoked after evaluation and
/// `target.stage()?`.
type AnimationHook = Box<dyn FnMut(Option<&Path>) -> Result<(), AssetBackendError> + Send>;

/// The detail [`HookBackend`] gives a failed save.
const SAVE_DETAIL: &str = "synthetic save failure";

/// An Asset Execution Backend whose every step can be scripted.
///
/// Unscripted, it loads anything, reports `operation` for every optimize or
/// maintenance step, stages and saves `saved <name>` in Apply, and writes
/// `converted` to an Apply Animation output when evaluation and operation
/// report a change. `panic_at` names one internal step that panics instead.
struct HookBackend {
    operation: HookOutcome,
    panic_at: Option<&'static str>,
    load: Option<LoadHook>,
    save: Option<SaveHook>,
    animation: Option<AnimationHook>,
    /// What Animation evaluation answers; `None` defaults to `Changed`.
    evaluation: Option<HookOutcome>,
    calls: Vec<String>,
    texture_variant: Option<TextureVariant>,
    texture_operations: Option<AssetOperations>,
    mesh_variant: Option<MeshVariant>,
    modes: Vec<ExecutionMode>,
    observed_paths: Vec<PathBuf>,
    loaded_paths: Vec<PathBuf>,
    saved: Option<PathBuf>,
    finished: Vec<AssetExecutionResult>,
}

impl Default for HookBackend {
    fn default() -> Self {
        Self {
            operation: HookOutcome::Changed,
            panic_at: None,
            load: None,
            save: None,
            animation: None,
            evaluation: None,
            calls: Vec::new(),
            texture_variant: None,
            texture_operations: None,
            mesh_variant: None,
            modes: Vec::new(),
            observed_paths: Vec::new(),
            loaded_paths: Vec::new(),
            saved: None,
            finished: Vec::new(),
        }
    }
}

impl HookBackend {
    /// Records one step and panics if it is the scripted panic.
    fn enter(&mut self, call: &'static str) {
        self.calls.push(call.to_owned());
        if self.panic_at == Some(call) {
            panic!("{call} backend panicked");
        }
    }

    fn count(&self, call: &str) -> usize {
        self.calls.iter().filter(|made| *made == call).count()
    }

    fn observed_path(&self) -> Option<&Path> {
        self.observed_paths.last().map(PathBuf::as_path)
    }

    fn run_load(&mut self, call: &'static str, path: &Path) -> Result<(), AssetBackendError> {
        self.loaded_paths.push(path.to_path_buf());
        self.enter(call);
        match self.load.as_mut() {
            Some(hook) => hook(path).map_err(AssetBackendError::Load),
            None => Ok(()),
        }
    }

    fn run_save(
        &mut self,
        call: &'static str,
        source: &Path,
        staged: &Path,
    ) -> Result<(), AssetBackendError> {
        self.saved = Some(staged.to_path_buf());
        self.enter(call);
        if let Some(hook) = self.save.as_mut() {
            return if hook(staged) {
                Ok(())
            } else {
                Err(AssetBackendError::Save(SAVE_DETAIL.to_owned()))
            };
        }
        let name = source.file_name().unwrap();
        std::fs::write(staged, format!("saved {}", name.to_string_lossy())).unwrap();
        Ok(())
    }
}

impl AssetExecutionBackend for HookBackend {
    fn optimize_texture(
        &mut self,
        path: &Path,
        variant: TextureVariant,
        operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.texture_variant = Some(variant);
        self.observed_paths.push(path.to_path_buf());
        self.run_load("load_texture", path)?;
        self.texture_operations = Some(operations);
        self.modes.push(target.mode());
        self.enter("optimize_texture");
        match &self.operation {
            HookOutcome::Failed(detail) => {
                return Err(AssetBackendError::Operation(detail.clone()));
            }
            HookOutcome::Unchanged => return Ok(()),
            HookOutcome::Changed => {}
        }
        if let Some(staged) = target.stage()? {
            self.run_save("save_texture", path, staged)?;
        }
        Ok(())
    }

    fn optimize_mesh(
        &mut self,
        path: &Path,
        variant: MeshVariant,
        operations: AssetOperations,
        _mod_root: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.mesh_variant = Some(variant);
        self.observed_paths.push(path.to_path_buf());
        self.run_load("load_mesh", path)?;
        let mode = target.mode();
        let mut would_change = false;
        if operations.contains(AssetOperation::Optimization) {
            self.modes.push(mode);
            self.enter("optimize_mesh");
            match &self.operation {
                HookOutcome::Failed(detail) => {
                    return Err(AssetBackendError::Operation(detail.clone()));
                }
                HookOutcome::Changed => would_change = true,
                HookOutcome::Unchanged => {}
            }
        }
        if operations.contains(AssetOperation::MeshReferenceMaintenance) {
            self.modes.push(mode);
            self.enter("maintain_mesh_references");
            match &self.operation {
                HookOutcome::Failed(detail) => {
                    return Err(AssetBackendError::ReferenceMaintenance(detail.clone()));
                }
                HookOutcome::Changed => would_change = true,
                HookOutcome::Unchanged => {}
            }
        }
        if would_change && let Some(staged) = target.stage()? {
            self.run_save("save_mesh", path, staged)?;
        }
        Ok(())
    }

    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.observed_paths.push(path.to_path_buf());
        self.enter("evaluate_animation");
        match self.evaluation.as_ref().unwrap_or(&HookOutcome::Changed) {
            HookOutcome::Failed(detail) => {
                return Err(AssetBackendError::Evaluation(detail.clone()));
            }
            HookOutcome::Unchanged => return Ok(()),
            HookOutcome::Changed => {}
        }
        let mode = target.mode();
        let staged = target.stage()?;
        self.modes.push(mode);
        self.saved = staged.map(Path::to_path_buf);
        self.enter("optimize_animation");
        if let Some(hook) = self.animation.as_mut() {
            return hook(staged);
        }
        match &self.operation {
            HookOutcome::Failed(detail) => Err(AssetBackendError::Operation(detail.clone())),
            HookOutcome::Unchanged => Ok(()),
            HookOutcome::Changed => {
                if let Some(output) = staged {
                    std::fs::write(output, "converted").unwrap();
                }
                Ok(())
            }
        }
    }

    fn attempt_finished(&mut self, _asset: &RoutedAsset, result: &AssetExecutionResult) {
        self.finished.push(result.clone());
    }
}

/// One [`HookBackend`] shared between a scenario and the run it drives: it is
/// both the backend and the [`AssetBackendFactory`] the Run Toolset creates it
/// through, so the scenario can inspect it after the run.
#[derive(Clone)]
struct SharedBackend(Arc<Mutex<HookBackend>>);

impl SharedBackend {
    fn new(backend: HookBackend) -> Self {
        Self(Arc::new(Mutex::new(backend)))
    }

    fn backend(&self) -> MutexGuard<'_, HookBackend> {
        // A contained backend panic poisons the lock; its state is still whole.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl AssetBackendFactory for SharedBackend {
    /// Hands the Run Toolset the scenario's own backend, with no diagnostics.
    fn create(
        &mut self,
        _stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        Ok(BackendCreation::Created {
            backend: Box::new(self.clone()),
            diagnostics: Vec::new(),
        })
    }
}

/// Every call goes to the shared [`HookBackend`].
impl AssetExecutionBackend for SharedBackend {
    fn optimize_texture(
        &mut self,
        path: &Path,
        variant: TextureVariant,
        operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.backend()
            .optimize_texture(path, variant, operations, target)
    }

    fn optimize_mesh(
        &mut self,
        path: &Path,
        variant: MeshVariant,
        operations: AssetOperations,
        mod_root: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.backend()
            .optimize_mesh(path, variant, operations, mod_root, target)
    }

    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.backend().optimize_animation(path, target)
    }

    fn attempt_finished(&mut self, asset: &RoutedAsset, result: &AssetExecutionResult) {
        self.backend().attempt_finished(asset, result);
    }
}

/// Runs `backend` over `root` through the Run Executor, Safety Cleanup
/// included, with an optional observation sink. The profile prefers
/// conversion, so requested native Texture work also converts TGAs and
/// maintains the references of every Mesh.
fn run_with_observations(
    root: &Path,
    mode: ExecutionMode,
    requested: &[RequestedWork],
    backend: &SharedBackend,
    observations: Option<&dyn RunObservationSink>,
) -> OptimizationRunResult {
    let backend = backend.clone();
    let toolset = ScriptedToolset::default().with_backend_factory(move || backend.clone());
    RunExecutor.execute(
        &common::request(mode, root, requested),
        RunServices {
            observations,
            configuration: Some(&*converting_configuration(Arc::new(toolset))),
        },
        &CancellationToken::new(),
        create_run_id(),
    )
}

/// Runs `backend` over `root` through the Run Executor without an observation
/// sink.
fn run(
    root: &Path,
    mode: ExecutionMode,
    requested: &[RequestedWork],
    backend: &SharedBackend,
) -> OptimizationRunResult {
    run_with_observations(root, mode, requested, backend, None)
}

/// Returns the sole Asset attempt's result from `result`.
fn single_attempt(result: &OptimizationRunResult) -> &AssetExecutionResult {
    assert_eq!(
        result.asset_attempts().len(),
        1,
        "expected one Asset attempt, got {:?}",
        result.asset_attempts()
    );
    &result.asset_attempts()[0].result
}

/// Returns the Asset attempt result for `path` from `result`.
fn attempt_for<'a>(result: &'a OptimizationRunResult, path: &Path) -> &'a AssetExecutionResult {
    &result
        .asset_attempts()
        .iter()
        .find(|attempt| attempt.asset.execution_path() == path)
        .unwrap_or_else(|| {
            panic!(
                "missing attempt for {} in {:?}",
                path.display(),
                result.asset_attempts()
            )
        })
        .result
}

/// Asserts the one attempt of `result` is the spec's contained panic:
/// `BackendException`, unknown mutation, unsafe, and a Failed run.
fn assert_contained_panic(result: &OptimizationRunResult, boundary: &str, path: &Path) {
    assert_eq!(result.outcome(), RunOutcome::Failed, "{boundary}");
    assert_eq!(result.asset_attempts().len(), 1, "{boundary}");
    let attempt = &result.asset_attempts()[0].result;
    assert_eq!(
        attempt.failure(),
        Some(AssetExecutionFailure::BackendException),
        "{boundary}"
    );
    assert_eq!(
        attempt.failure_category(),
        Some(ExecutionFailureCategory::Contract),
        "{boundary}"
    );
    assert_eq!(attempt.phase(), RunPhase::ProcessingAssets, "{boundary}");
    assert_eq!(
        attempt.mutation_state(),
        MutationState::PartialOrUnknown,
        "{boundary}"
    );
    assert!(!attempt.safe_to_continue(), "{boundary}");
    assert_eq!(attempt.affected_path(), path, "{boundary}");
    assert!(
        attempt
            .message()
            .contains(&format!("{boundary} backend panicked")),
        "{boundary}: {}",
        attempt.message()
    );
    assert!(result.cleanup_failures().is_empty(), "{boundary}");
}

/// A failed Texture save preserves the original and abandons its staged file.
#[test]
fn a_failed_texture_save_preserves_the_original_and_its_staging_is_removed() {
    let root = mod_root("texture-save-failure");
    let source = root.join("native.dds");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new(|path| {
            std::fs::write(path, "partial output").unwrap();
            false
        })),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert_eq!(result.failure(), Some(AssetExecutionFailure::SaveFailed));
    assert_eq!(result.service_detail(), SAVE_DETAIL);
    assert_eq!(result.mutation_state(), MutationState::None);
    assert!(result.safe_to_continue());
    assert_eq!(result.affected_path(), source);
    assert_eq!(read(&source), "original");
    assert!(!shared.backend().saved.as_ref().unwrap().exists());
}

/// Source removal after committing a converted Texture:
/// - Holding a non-delete-sharing handle on the source makes Windows deny
///   `PinnedSource::remove_verified`, leaving both files intact
///   (`MutationState::Committed`, `safe_to_continue == true`, with concrete
///   OS error detail).
/// - Unlinking the source before removal fails pre-removal verification
///   (`MutationState::Committed`, `safe_to_continue == false`).
/// - Attempting to truncate or overwrite the source while pinned is denied by
///   the pin, leaving the source intact when removal is also denied by a lock.
///
/// Post-publish output loss/corruption is unit-tested directly in
/// `crates/cao-core/src/execution.rs`.
#[test]
fn a_failed_source_removal_after_commit_reports_what_survived() {
    // (row, kind, usable)
    let rows = [
        ("both usable", 0, true),
        ("source missing", 1, false),
        ("source truncation attempt", 2, true),
        ("source overwrite attempt", 3, true),
    ];
    for (row, kind, usable) in rows {
        let root = mod_root(&format!("texture-removal-{kind}"));
        let source = root.join("source.tga");
        let output = root.join("source.dds");
        write(&source, "original");
        let denied = Arc::new(Mutex::new(None));
        let source_lock = Arc::new(Mutex::new(None::<File>));
        let shared = SharedBackend::new(HookBackend {
            save: Some(Box::new({
                let (source, denied, source_lock) =
                    (source.clone(), denied.clone(), source_lock.clone());
                move |path| {
                    std::fs::write(path, "converted").unwrap();
                    match kind {
                        1 => std::fs::remove_file(&source).unwrap(),
                        2 => {
                            let opened =
                                OpenOptions::new().write(true).truncate(true).open(&source);
                            *denied.lock().unwrap() = Some(opened.is_err());
                        }
                        3 => {
                            let written = OpenOptions::new()
                                .write(true)
                                .open(&source)
                                .and_then(|mut file| file.write_all(b"damaged!"));
                            *denied.lock().unwrap() = Some(written.is_err());
                        }
                        _ => {}
                    }
                    if usable {
                        // Deny delete sharing so `PinnedSource::remove_verified`
                        // genuinely fails on Windows while leaving both files intact.
                        let handle = Open::new(Access::READ_DATA, Share::READ)
                            .open(&source)
                            .unwrap();
                        *source_lock.lock().unwrap() = Some(handle);
                    }
                    true
                }
            })),
            ..HookBackend::default()
        });

        let run_result = run(
            &root,
            ExecutionMode::Apply,
            &[RequestedWork::NativeTextureOptimization],
            &shared,
        );
        drop(source_lock);

        assert_eq!(
            run_result.outcome(),
            if usable {
                RunOutcome::CompletedWithFailures
            } else {
                RunOutcome::Failed
            },
            "{row}"
        );
        assert!(run_result.cleanup_failures().is_empty(), "{row}");
        let result = single_attempt(&run_result);
        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::SourceRemovalFailed),
            "{row}"
        );
        if kind >= 2 {
            assert_eq!(
                *denied.lock().unwrap(),
                Some(true),
                "{row}: the pin denies writers"
            );
        }
        assert_eq!(result.mutation_state(), MutationState::Committed, "{row}");
        assert_eq!(result.safe_to_continue(), usable, "{row}");
        assert_eq!(result.affected_path(), source, "{row}");
        assert_eq!(result.operation(), "remove_texture_source", "{row}");
        assert_eq!(read(&output), "converted", "{row}");
        if usable {
            assert!(
                !result.service_detail().is_empty(),
                "{row}: expected OS error detail"
            );
            assert_eq!(read(&source), "original", "{row}");
        } else {
            assert!(!source.exists(), "{row}");
        }
    }
}

/// A source swapped during load still yields the output made from the bytes
/// that were loaded, and removal never deletes the newcomer.
#[test]
fn a_source_replaced_during_load_is_never_removed() {
    let root = mod_root("texture-source-newcomer");
    let source = root.join("source.tga");
    let old = root.join("old-source.tga");
    write(&source, "original");
    let loaded = Arc::new(Mutex::new(String::new()));
    let shared = SharedBackend::new(HookBackend {
        load: Some(Box::new({
            let (source, old, loaded) = (source.clone(), old.clone(), loaded.clone());
            move |_| {
                *loaded.lock().unwrap() = read(&source);
                std::fs::rename(&source, &old).unwrap();
                std::fs::write(&source, "newcomer").unwrap();
                Ok(())
            }
        })),
        save: Some(Box::new({
            let loaded = loaded.clone();
            move |path| {
                std::fs::write(path, format!("{} converted", loaded.lock().unwrap())).unwrap();
                true
            }
        })),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert_eq!(
        result.failure(),
        Some(AssetExecutionFailure::SourceRemovalFailed)
    );
    assert_eq!(result.mutation_state(), MutationState::Committed);
    assert_eq!(read(&root.join("source.dds")), "original converted");
    assert_eq!(read(&source), "newcomer");
    assert_eq!(read(&old), "original");
}

/// A native Texture replaced during load is never overwritten by publication.
#[test]
fn a_native_texture_replaced_during_load_is_never_published_over() {
    let root = mod_root("texture-destination-newcomer");
    let native = root.join("native.dds");
    let old = root.join("old-native.dds");
    write(&native, "original");
    let loaded = Arc::new(Mutex::new(String::new()));
    let shared = SharedBackend::new(HookBackend {
        load: Some(Box::new({
            let (native, old, loaded) = (native.clone(), old.clone(), loaded.clone());
            move |_| {
                *loaded.lock().unwrap() = read(&native);
                std::fs::rename(&native, &old).unwrap();
                std::fs::write(&native, "newcomer").unwrap();
                Ok(())
            }
        })),
        save: Some(Box::new({
            let loaded = loaded.clone();
            move |path| {
                std::fs::write(path, format!("{} optimized", loaded.lock().unwrap())).unwrap();
                true
            }
        })),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert!(!result.succeeded());
    assert_eq!(result.mutation_state(), MutationState::None);
    assert_eq!(read(&native), "newcomer");
    assert_eq!(read(&old), "original");
}

/// A panicking Texture save is unsafe, leaves the original untouched, and
/// Safety Cleanup removes the partial staged output.
#[test]
fn a_panicking_texture_save_is_unsafe_and_leaves_the_original_whole() {
    let root = mod_root("texture-save-panic");
    let source = root.join("native.dds");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new(|path| {
            std::fs::write(path, "partial output").unwrap();
            panic!("save_texture backend panicked")
        })),
        ..HookBackend::default()
    });

    let result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert_contained_panic(&result, "save_texture", &source);
    assert_eq!(read(&source), "original");
    let staged = shared.backend().saved.clone().unwrap();
    assert_sibling(&staged, &source);
    assert!(
        !staged.exists(),
        "Safety Cleanup removed the partial output"
    );
}

#[test]
fn a_texture_operation_failure_keeps_its_message_apart_from_the_service_detail() {
    let root = mod_root("texture-operation-failure");
    let source = root.join("fixture.dds");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        operation: HookOutcome::failed("synthetic Texture service error"),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::DryRun,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    let result = single_attempt(&run_result);
    assert_eq!(
        result.failure(),
        Some(AssetExecutionFailure::OperationFailed)
    );
    assert_eq!(result.message(), "Failed to optimize Texture.");
    assert_eq!(result.service_detail(), "synthetic Texture service error");
    assert_eq!(result.operation(), "optimize_texture");
}

/// The Texture writer receives a staged file that already exists. Once the
/// save fails, the attempt abandons that file itself, so Safety Cleanup finds
/// nothing left.
#[test]
fn the_texture_writer_receives_registered_staging_that_a_failed_save_abandons() {
    let root = mod_root("texture-staging-registered");
    let source = root.join("native.dds");
    write(&source, "original");
    let reserved = Arc::new(Mutex::new(false));
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new({
            let reserved = reserved.clone();
            move |path| {
                *reserved.lock().unwrap() = path.is_file();
                std::fs::write(path, "partial output").unwrap();
                false
            }
        })),
        ..HookBackend::default()
    });
    let before_cleanup = Arc::new(Mutex::new(None));
    let sink = RecordingSink::on_first_record_of(RunPhase::SafetyCleanup, {
        let (root, shared, before_cleanup) =
            (root.clone(), shared.clone(), Arc::clone(&before_cleanup));
        move || {
            let staged = shared.backend().saved.clone().unwrap();
            *before_cleanup.lock().unwrap() = Some((staged.exists(), names(&root)));
        }
    });

    let run_result = run_with_observations(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
        Some(&sink),
    );

    assert!(
        *reserved.lock().unwrap(),
        "the staged file existed before the save"
    );
    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    let result = single_attempt(&run_result);
    assert_eq!(result.failure(), Some(AssetExecutionFailure::SaveFailed));
    let (existed_before_cleanup, names_before_cleanup) = before_cleanup
        .lock()
        .unwrap()
        .clone()
        .expect("observed SafetyCleanup");
    assert!(
        !existed_before_cleanup,
        "the failed attempt abandoned its staging before Safety Cleanup"
    );
    assert_eq!(names_before_cleanup, [".cao-staging", "native.dds"]);
    assert!(run_result.cleanup_failures().is_empty());
    assert_eq!(read(&source), "original");
}

/// A destination obstructed by an unowned directory fails without mutation,
/// safe to continue, and the obstruction is kept.
#[test]
fn a_destination_obstructed_by_a_directory_is_refused_without_mutation() {
    // (row, requested work, source, destination, failing boundary)
    let rows = [
        (
            "texture conversion",
            RequestedWork::NativeTextureOptimization,
            "source.tga",
            "source.dds",
            "commit_texture",
        ),
        (
            "mesh",
            RequestedWork::StandardMeshOptimization,
            "actor.nif",
            "actor.nif",
            "commit_mesh",
        ),
        (
            "animation",
            RequestedWork::AnimationOptimization,
            "Walk.hkx",
            "Walk.hkx",
            "commit_animation",
        ),
    ];
    for (row, requested, source, destination, operation) in rows {
        let root = mod_root(&format!("obstructed-{destination}"));
        let source = root.join(source);
        let destination = root.join(destination);
        let shared = SharedBackend::new(HookBackend::default());
        let run_result = if source != destination {
            write(&destination.join("unowned"), "keep");
            write(&source, "original");
            run(&root, ExecutionMode::Apply, &[requested], &shared)
        } else {
            // An in-place Asset must start as a regular file for discovery to
            // route it; replacing it with an obstructing directory right as
            // ProcessingAssets opens exercises publication refusal.
            write(&source, "original");
            let sink = RecordingSink::on_first_record_of(RunPhase::ProcessingAssets, {
                let (source, destination) = (source.clone(), destination.clone());
                move || {
                    std::fs::remove_file(&source).unwrap();
                    write(&destination.join("unowned"), "keep");
                }
            });
            run_with_observations(
                &root,
                ExecutionMode::Apply,
                &[requested],
                &shared,
                Some(&sink),
            )
        };

        assert_eq!(
            run_result.outcome(),
            RunOutcome::CompletedWithFailures,
            "{row}"
        );
        assert!(run_result.cleanup_failures().is_empty(), "{row}");
        let result = single_attempt(&run_result);
        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::CommitFailed),
            "{row}"
        );
        assert_eq!(result.operation(), operation, "{row}");
        assert_eq!(result.affected_path(), destination, "{row}");
        assert_eq!(result.mutation_state(), MutationState::None, "{row}");
        assert!(result.safe_to_continue(), "{row}: {result:?}");
        assert_eq!(read(&destination.join("unowned")), "keep", "{row}");
        if source != destination {
            assert_eq!(read(&source), "original", "{row}");
        }
        assert!(
            names(&root)
                .iter()
                .all(|name| !is_staging_name(name.as_ref()) || name == ".cao-staging"),
            "{row}: {:?}",
            names(&root)
        );
    }
}

/// When the destination is published but releasing its temporary name fails,
/// the mutation is Committed and unsafe, the bytes survive Safety Cleanup,
/// and a converted source is never removed.
#[test]
fn a_failed_release_after_publication_keeps_the_committed_output() {
    // (row, requested work, source, destination, expected bytes, operation)
    let rows = [
        (
            "native Texture",
            vec![RequestedWork::NativeTextureOptimization],
            "native.dds",
            "native.dds",
            "saved native.dds",
            "commit_texture",
        ),
        (
            "convertible Texture",
            vec![RequestedWork::NativeTextureOptimization],
            "source.tga",
            "source.dds",
            "saved source.tga",
            "commit_texture",
        ),
        (
            "Mesh optimization",
            vec![RequestedWork::StandardMeshOptimization],
            "actor.nif",
            "actor.nif",
            "saved actor.nif",
            "commit_mesh",
        ),
        (
            "Mesh Reference Maintenance",
            vec![RequestedWork::NativeTextureOptimization],
            "actor.nif",
            "actor.nif",
            "saved actor.nif",
            "commit_mesh",
        ),
        (
            "Animation",
            vec![RequestedWork::AnimationOptimization],
            "Walk.hkx",
            "Walk.hkx",
            "converted",
            "commit_animation",
        ),
    ];
    for (index, (row, requested, source, destination, expected, operation)) in
        rows.into_iter().enumerate()
    {
        let root = mod_root(&format!("release-failure-{index}"));
        let source = root.join(source);
        let destination = root.join(destination);
        // A conversion's destination starts free: it never replaces a DDS.
        write(&source, "original");
        // Writes the staged bytes, then blocks the release that follows publication.
        let saving = {
            let root = root.clone();
            move |path: &Path| {
                std::fs::write(path, expected).unwrap();
                block_release(&root)
            }
        };
        let mut backend = HookBackend::default();
        if operation == "commit_animation" {
            backend.animation = Some(Box::new(move |output| {
                if saving(output.unwrap()) {
                    Ok(())
                } else {
                    Err(AssetBackendError::Operation(
                        "scratch setup failed".to_owned(),
                    ))
                }
            }));
        } else {
            backend.save = Some(Box::new(saving));
        }
        let shared = SharedBackend::new(backend);

        let run_result = run(&root, ExecutionMode::Apply, &requested, &shared);

        assert_eq!(run_result.outcome(), RunOutcome::Failed, "{row}");
        assert!(run_result.cleanup_failures().is_empty(), "{row}");
        let result = single_attempt(&run_result);
        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::CommitFailed),
            "{row}: {result:?}"
        );
        assert_eq!(result.mutation_state(), MutationState::Committed, "{row}");
        assert!(!result.safe_to_continue(), "{row}");
        assert_eq!(result.operation(), operation, "{row}");
        assert!(!result.service_detail().is_empty(), "{row}");
        assert_eq!(read(&destination), expected, "{row}");
        if source != destination {
            assert_eq!(read(&source), "original", "{row}");
        }
        assert!(!shared.backend().saved.as_ref().unwrap().exists(), "{row}");
    }
}

/// The primary failure stays the save failure; the cleanup failure belongs to
/// Safety Cleanup, which keeps the unregistered content it found.
#[test]
fn a_staging_cleanup_failure_keeps_the_primary_failure_and_unregistered_content() {
    let root = mod_root("texture-cleanup-failure");
    let source = root.join("native.dds");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new(|path| {
            std::fs::remove_file(path).unwrap();
            write(&path.join("unregistered"), "keep");
            false
        })),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    let result = single_attempt(&run_result);
    assert_eq!(result.failure(), Some(AssetExecutionFailure::SaveFailed));
    let failures = run_result.cleanup_failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(
        failures[0].code,
        RunFailureCode::TemporaryArtifactCleanupFailed
    );
    let staged = shared.backend().saved.clone().unwrap();
    assert_eq!(read(&staged.join("unregistered")), "keep");
    assert_eq!(read(&source), "original");
}

/// A panic while loading or optimizing a Texture saves nothing and leaves the
/// original untouched.
#[test]
fn a_panicking_texture_load_or_optimization_saves_nothing() {
    for boundary in ["load_texture", "optimize_texture"] {
        let root = mod_root(&format!("texture-{boundary}-panic"));
        let source = root.join("native.dds");
        write(&source, "original");
        let shared = SharedBackend::new(HookBackend {
            panic_at: Some(boundary),
            ..HookBackend::default()
        });

        let result = run(
            &root,
            ExecutionMode::Apply,
            &[RequestedWork::NativeTextureOptimization],
            &shared,
        );

        assert_contained_panic(&result, boundary, &source);
        assert_eq!(shared.backend().count("save_texture"), 0, "{boundary}");
        assert_eq!(read(&source), "original", "{boundary}");
    }
}

/// A native Texture is written to a staged sibling before replacing its source.
#[test]
fn a_native_texture_is_saved_to_staging_and_then_replaces_the_source() {
    let root = mod_root("texture-native-commit");
    let source = root.join("native.dds");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new({
            let source = source.clone();
            move |path| {
                // The source is only replaced once the staged save completes.
                assert_ne!(path, source);
                assert_eq!(read(&source), "original");
                std::fs::write(path, "optimized").unwrap();
                true
            }
        })),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::Succeeded);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert!(result.succeeded(), "{result:?}");
    assert_eq!(result.mutation_state(), MutationState::Committed);
    assert_eq!(read(&source), "optimized");
    let staged = shared.backend().saved.clone().unwrap();
    assert_sibling(&staged, &source);
    assert!(!staged.exists());
}

/// Conversion loads the Texture as Convertible and requests conversion only;
/// Apply commits the destination before removing the source, and Dry Run
/// neither saves, removes nor stages.
///
/// The destination starts free: a conversion never replaces a DDS that is
/// already there (see [`a_conversion_never_replaces_an_existing_dds`]).
#[test]
fn conversion_only_work_converts_in_apply_and_only_evaluates_in_dry_run() {
    for (mode, saves) in [(ExecutionMode::Apply, 1), (ExecutionMode::DryRun, 0)] {
        let root = mod_root(&format!("texture-conversion-only-{mode:?}"));
        let source = root.join("Source.Name.TgA");
        let destination = root.join("Source.Name.dds");
        write(&source, "original");
        let shared = SharedBackend::new(HookBackend {
            save: Some(Box::new({
                let destination = destination.clone();
                move |path| {
                    assert_sibling(path, &destination);
                    // Saving goes to the staged sibling; nothing is at the
                    // destination until publication.
                    assert!(!destination.exists());
                    std::fs::write(path, "converted").unwrap();
                    true
                }
            })),
            ..HookBackend::default()
        });

        let run_result = run(
            &root,
            mode,
            &[RequestedWork::NativeTextureOptimization],
            &shared,
        );

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{mode:?}");
        assert!(run_result.cleanup_failures().is_empty(), "{mode:?}");
        let result = single_attempt(&run_result);
        assert!(result.succeeded(), "{mode:?}: {result:?}");
        let backend = shared.backend();
        assert_eq!(backend.count("load_texture"), 1);
        assert_eq!(backend.count("optimize_texture"), 1);
        assert_eq!(backend.texture_variant, Some(TextureVariant::Convertible));
        let operations = backend.texture_operations.unwrap();
        assert!(!operations.contains(AssetOperation::Optimization));
        assert!(operations.contains(AssetOperation::Conversion));
        assert_eq!(backend.modes, [mode]);
        assert_eq!(backend.count("save_texture"), saves);
        if mode == ExecutionMode::Apply {
            assert_eq!(result.mutation_state(), MutationState::Committed);
            assert_eq!(read(&destination), "converted");
            assert!(!source.exists());
            assert!(!backend.saved.as_ref().unwrap().exists());
        } else {
            assert_eq!(result.mutation_state(), MutationState::None);
            assert_eq!(read(&source), "original");
            assert!(!destination.exists());
            assert!(!root.join(".cao-staging").exists());
        }
    }
}

/// A mod that ships `Source.tga` beside `Source.dds` keeps both. The DDS is
/// the file the game loads; converting would replace it with a re-encode of
/// the TGA and then delete the TGA, and nothing could undo that. The attempt
/// completes with no mutation before the backend loads anything, in Apply and
/// in Dry Run alike, and stages nothing.
#[test]
fn a_conversion_never_replaces_an_existing_dds() {
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        let root = mod_root(&format!("texture-conversion-occupied-{mode:?}"));
        let source = root.join("Source.tga");
        let destination = root.join("Source.dds");
        write(&source, "original");
        write(&destination, "authored");
        // Both files are routed; leaving the native DDS unchanged ensures it
        // stays untouched while verifying the TGA is never handed to the backend.
        let shared = SharedBackend::new(HookBackend {
            operation: HookOutcome::Unchanged,
            ..HookBackend::default()
        });

        let run_result = run(
            &root,
            mode,
            &[RequestedWork::NativeTextureOptimization],
            &shared,
        );

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{mode:?}");
        assert!(run_result.cleanup_failures().is_empty(), "{mode:?}");
        let result = attempt_for(&run_result, &source);
        assert!(result.succeeded(), "{mode:?}: {result:?}");
        assert_eq!(result.mutation_state(), MutationState::None, "{mode:?}");
        assert!(
            !shared.backend().observed_paths.contains(&source),
            "{mode:?}: {:?}",
            shared.backend().observed_paths
        );
        assert_eq!(read(&destination), "authored", "{mode:?}");
        assert_eq!(read(&source), "original", "{mode:?}");
        assert_eq!(names(&root), ["Source.dds", "Source.tga"], "{mode:?}");
    }
}

/// A DDS that appears at a conversion's destination while the backend is
/// saving is kept too: the capture found the destination free, so publication
/// refuses the file that has arrived since. Nothing is committed and the
/// source stays.
#[test]
fn a_dds_that_appears_during_a_conversion_is_kept() {
    let root = mod_root("texture-conversion-raced");
    let source = root.join("Source.tga");
    let destination = root.join("Source.dds");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new({
            let destination = destination.clone();
            move |path| {
                std::fs::write(path, "converted").unwrap();
                std::fs::write(&destination, "arrived").unwrap();
                true
            }
        })),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert_eq!(
        result.failure(),
        Some(AssetExecutionFailure::CommitFailed),
        "{result:?}"
    );
    assert_eq!(result.mutation_state(), MutationState::None);
    assert!(result.safe_to_continue(), "{result:?}");
    assert_eq!(read(&destination), "arrived");
    assert_eq!(read(&source), "original");
}

/// A failed Mesh save preserves the original and abandons its staged sibling.
#[test]
fn a_failed_mesh_save_preserves_the_original() {
    let root = mod_root("mesh-save-failure");
    let source = root.join("actor.nif");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new(|path| {
            std::fs::write(path, "partial output").unwrap();
            false
        })),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::StandardMeshOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert_eq!(result.failure(), Some(AssetExecutionFailure::SaveFailed));
    assert_eq!(result.service_detail(), SAVE_DETAIL);
    assert_eq!(result.mutation_state(), MutationState::None);
    assert!(result.safe_to_continue());
    assert_eq!(result.affected_path(), source);
    assert_eq!(result.operation(), "save_mesh");
    assert_eq!(read(&source), "original");
    assert!(!shared.backend().saved.as_ref().unwrap().exists());
}

/// A panic at any Mesh execution boundary is unsafe, saves nothing before the
/// panic, and preserves the original.
#[test]
fn a_panicking_mesh_call_is_unsafe_and_preserves_the_original() {
    for boundary in [
        "load_mesh",
        "optimize_mesh",
        "maintain_mesh_references",
        "save_mesh",
    ] {
        let root = mod_root(&format!("mesh-{boundary}-panic"));
        let source = root.join("actor.nif");
        write(&source, "original");
        let mut backend = HookBackend {
            panic_at: Some(boundary),
            ..HookBackend::default()
        };
        if boundary == "save_mesh" {
            backend.panic_at = None;
            backend.save = Some(Box::new(|path| {
                std::fs::write(path, "partial output").unwrap();
                panic!("save_mesh backend panicked")
            }));
        }
        let shared = SharedBackend::new(backend);

        let result = run(
            &root,
            ExecutionMode::Apply,
            &[
                RequestedWork::StandardMeshOptimization,
                RequestedWork::NativeTextureOptimization,
            ],
            &shared,
        );

        assert_contained_panic(&result, boundary, &source);
        assert_eq!(read(&source), "original", "{boundary}");
        let backend = shared.backend();
        if boundary == "save_mesh" {
            assert!(!backend.saved.clone().unwrap().exists(), "{boundary}");
        } else {
            assert_eq!(backend.count("save_mesh"), 0, "{boundary}");
        }
    }
}

#[test]
fn an_ordinary_mesh_failure_names_its_operation_and_is_safe_to_continue() {
    for boundary in ["load_mesh", "optimize_mesh", "maintain_mesh_references"] {
        let root = mod_root(&format!("mesh-{boundary}-failure"));
        let source = root.join("actor.nif");
        write(&source, "original");
        let shared = SharedBackend::new(HookBackend {
            operation: HookOutcome::failed("synthetic Mesh service error"),
            load: (boundary == "load_mesh").then(|| {
                Box::new(|_: &Path| {
                    Err(LoadFailure::Undecodable(
                        "synthetic Mesh service error".to_owned(),
                    ))
                }) as LoadHook
            }),
            ..HookBackend::default()
        });
        let requested = if boundary == "maintain_mesh_references" {
            RequestedWork::NativeTextureOptimization
        } else {
            RequestedWork::StandardMeshOptimization
        };

        let run_result = run(&root, ExecutionMode::Apply, &[requested], &shared);

        assert_eq!(
            run_result.outcome(),
            RunOutcome::CompletedWithFailures,
            "{boundary}"
        );
        assert!(run_result.cleanup_failures().is_empty(), "{boundary}");
        let result = single_attempt(&run_result);
        let expected = if boundary == "load_mesh" {
            AssetExecutionFailure::LoadFailed
        } else {
            AssetExecutionFailure::OperationFailed
        };
        assert_eq!(result.failure(), Some(expected), "{boundary}");
        assert_eq!(result.operation(), boundary);
        assert!(result.safe_to_continue(), "{boundary}");
        assert_eq!(result.affected_path(), source, "{boundary}");
        // A Mesh load failure carries the backend's cause too (audit CORE-9).
        assert_eq!(result.service_detail(), "synthetic Mesh service error");
        assert_eq!(shared.backend().count("save_mesh"), 0, "{boundary}");
        if boundary == "load_mesh" {
            // Apply quarantines an undecodable Mesh to `.caobad`, recording
            // the rename as a Committed Mutation while keeping the run safe.
            assert_eq!(result.mutation_state(), MutationState::Committed);
            assert!(!source.exists());
            assert_eq!(read(&root.join("actor.nif.caobad")), "original");
        } else {
            assert_eq!(result.mutation_state(), MutationState::None, "{boundary}");
            assert_eq!(read(&source), "original", "{boundary}");
        }
    }
}

#[test]
fn an_unchanged_apply_mesh_or_a_dry_run_mesh_is_never_staged() {
    for (mode, changed) in [(ExecutionMode::Apply, false), (ExecutionMode::DryRun, true)] {
        let root = mod_root(&format!("mesh-without-changes-{mode:?}"));
        let source = root.join("actor.nif");
        write(&source, "original");
        let shared = SharedBackend::new(HookBackend {
            operation: if changed {
                HookOutcome::Changed
            } else {
                HookOutcome::Unchanged
            },
            ..HookBackend::default()
        });

        let run_result = run(
            &root,
            mode,
            &[
                RequestedWork::StandardMeshOptimization,
                RequestedWork::NativeTextureOptimization,
            ],
            &shared,
        );

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{mode:?}");
        assert!(run_result.cleanup_failures().is_empty(), "{mode:?}");
        let result = single_attempt(&run_result);
        assert!(result.succeeded(), "{mode:?}");
        assert_eq!(result.mutation_state(), MutationState::None);
        let backend = shared.backend();
        assert_eq!(backend.count("optimize_mesh"), 1);
        assert_eq!(backend.count("maintain_mesh_references"), 1);
        assert_eq!(backend.count("save_mesh"), 0);
        assert_eq!(read(&source), "original");
        assert_eq!(names(&root), ["actor.nif"], "{mode:?}");
    }
}

/// Audit BE-6 and CORE-4: a staged output holding exactly the bytes of the
/// file it would replace is abandoned, not published, so a run over an
/// already optimized tree commits nothing. It applies to every in-place
/// output: a Mesh, a native Texture and an Animation. The default backend
/// saves `saved <name>` and converts an Animation to `converted`.
#[test]
fn an_output_identical_to_its_destination_is_never_published() {
    let rows = [
        (
            "Meshes/Actor.nif",
            "saved Actor.nif",
            RequestedWork::StandardMeshOptimization,
        ),
        (
            "Textures/Wall.dds",
            "saved Wall.dds",
            RequestedWork::NativeTextureOptimization,
        ),
        (
            "Meshes/Walk.hkx",
            "converted",
            RequestedWork::AnimationOptimization,
        ),
    ];
    for (index, (relative, output, requested)) in rows.into_iter().enumerate() {
        let root = mod_root(&format!("identical-output-{index}"));
        let source = root.join(relative);
        write(&source, output);
        let modified = std::fs::metadata(&source).unwrap().modified().unwrap();
        let shared = SharedBackend::new(HookBackend::default());

        let run_result = run(&root, ExecutionMode::Apply, &[requested], &shared);

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{relative}");
        assert!(run_result.cleanup_failures().is_empty(), "{relative}");
        let result = single_attempt(&run_result);
        assert!(result.succeeded(), "{relative}: {result:?}");
        assert_eq!(result.mutation_state(), MutationState::None, "{relative}");
        assert_eq!(read(&source), output, "{relative}");
        assert_eq!(
            std::fs::metadata(&source).unwrap().modified().unwrap(),
            modified,
            "{relative}: never rewritten"
        );
        let staged = shared
            .backend()
            .saved
            .clone()
            .expect("the backend wrote its output");
        assert!(
            !staged.exists(),
            "{relative}: the staged output is abandoned"
        );
    }
}

/// An output the same size as its destination but with other bytes is still
/// published: only identical bytes count as no change.
#[test]
fn an_output_of_the_same_size_with_other_bytes_is_published() {
    let root = mod_root("same-size-output");
    let source = root.join("Meshes/Actor.nif");
    // The same length as "saved Actor.nif", which the backend writes.
    write(&source, "SAVED ACTOR.NIF");
    let shared = SharedBackend::new(HookBackend::default());

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::StandardMeshOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::Succeeded);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert!(result.succeeded(), "{result:?}");
    assert_eq!(result.mutation_state(), MutationState::Committed);
    assert_eq!(read(&source), "saved Actor.nif");
}

/// Audit BE-7: an Animation the backend evaluates as unchanged is never
/// captured, staged or handed to the converter, in either mode.
#[test]
fn an_animation_that_needs_no_work_is_never_staged() {
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        let root = mod_root(&format!("animation-unchanged-{mode:?}"));
        let source = root.join("Walk.hkx");
        write(&source, "already 64-bit");
        let shared = SharedBackend::new(HookBackend {
            evaluation: Some(HookOutcome::Unchanged),
            ..HookBackend::default()
        });

        let run_result = run(
            &root,
            mode,
            &[RequestedWork::AnimationOptimization],
            &shared,
        );

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{mode:?}");
        assert!(run_result.cleanup_failures().is_empty(), "{mode:?}");
        let result = single_attempt(&run_result);
        assert!(result.succeeded(), "{mode:?}: {result:?}");
        assert_eq!(result.mutation_state(), MutationState::None);
        let backend = shared.backend();
        assert_eq!(backend.count("evaluate_animation"), 1);
        assert_eq!(backend.count("optimize_animation"), 0, "{mode:?}");
        assert_eq!(read(&source), "already 64-bit");
        assert_eq!(names(&root), ["Walk.hkx"], "{mode:?}: nothing staged");
    }
}

/// An Animation the backend cannot evaluate is an Operation Failure that
/// stages nothing and is safe to continue.
#[test]
fn an_animation_that_cannot_be_evaluated_fails_before_staging() {
    let root = mod_root("animation-evaluation-failure");
    let source = root.join("Walk.hkx");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        evaluation: Some(HookOutcome::failed("Cannot read Animation")),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::AnimationOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert_eq!(
        result.failure(),
        Some(AssetExecutionFailure::OperationFailed)
    );
    assert_eq!(result.operation(), "evaluate_animation");
    assert_eq!(result.service_detail(), "Cannot read Animation");
    assert!(result.safe_to_continue());
    assert_eq!(result.mutation_state(), MutationState::None);
    assert_eq!(shared.backend().count("optimize_animation"), 0);
    assert_eq!(names(&root), ["Walk.hkx"]);
}

/// When `.cao-staging` is obstructed after Preparing, Mesh staging fails as
/// unsafe without saving or touching either the Mesh or the obstruction.
#[test]
fn obstructed_mesh_staging_is_unsafe_and_touches_nothing() {
    let root = mod_root("mesh-staging-failure");
    let source = root.join("actor.nif");
    let obstruction = root.join(".cao-staging");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend::default());
    // Obstruct `.cao-staging` after Preparing so Preparing passes and
    // `stage_mesh` encounters the unowned entry during ProcessingAssets.
    let sink = RecordingSink::on_first_record_of(RunPhase::ProcessingAssets, {
        let obstruction = obstruction.clone();
        move || write(&obstruction, "unowned")
    });

    let run_result = run_with_observations(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::StandardMeshOptimization],
        &shared,
        Some(&sink),
    );

    assert_eq!(run_result.outcome(), RunOutcome::Failed);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert_eq!(result.failure(), Some(AssetExecutionFailure::StagingFailed));
    assert_eq!(result.mutation_state(), MutationState::None);
    assert!(!result.safe_to_continue());
    assert_eq!(result.operation(), "stage_mesh");
    assert_eq!(shared.backend().count("save_mesh"), 0);
    assert_eq!(read(&source), "original");
    assert_eq!(read(&obstruction), "unowned");
}

/// Each Mesh variant selects its corresponding load variant and loads once
/// with its routed path.
#[test]
fn a_mesh_loads_once_with_its_routed_path_and_variant() {
    let rows = [
        (
            "Meshes/Actor.NIF",
            MeshVariant::Standard,
            RequestedWork::StandardMeshOptimization,
        ),
        (
            "Meshes/Landscape.BTR",
            MeshVariant::Terrain,
            RequestedWork::TerrainMeshOptimization,
        ),
        (
            "Meshes/Landscape.BTO",
            MeshVariant::Terrain,
            RequestedWork::TerrainMeshOptimization,
        ),
    ];
    for (index, (relative, variant, requested)) in rows.into_iter().enumerate() {
        let root = mod_root(&format!("mesh-variant-{index}"));
        let source = root.join(relative);
        write(&source, "original");
        let shared = SharedBackend::new(HookBackend::default());

        let run_result = run(&root, ExecutionMode::Apply, &[requested], &shared);

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{relative}");
        assert!(run_result.cleanup_failures().is_empty(), "{relative}");
        let result = single_attempt(&run_result);
        assert!(result.succeeded(), "{relative}: {result:?}");
        let asset = &run_result.asset_attempts()[0].asset;
        let backend = shared.backend();
        assert_eq!(backend.count("load_mesh"), 1, "{relative}");
        assert_eq!(backend.observed_path(), Some(asset.execution_path()));
        assert_eq!(backend.mesh_variant, Some(variant), "{relative}");
    }
}

/// Any combination of optimization and Mesh Reference Maintenance is one load
/// and one staged save, published once.
#[test]
fn mesh_operations_share_one_load_and_one_staged_save() {
    // (row, optimizes, maintains, requested work)
    let rows = [
        (
            "optimization only",
            1,
            0,
            vec![RequestedWork::StandardMeshOptimization],
        ),
        (
            "maintenance only",
            0,
            1,
            vec![RequestedWork::NativeTextureOptimization],
        ),
        (
            "optimization and maintenance",
            1,
            1,
            vec![
                RequestedWork::StandardMeshOptimization,
                RequestedWork::NativeTextureOptimization,
            ],
        ),
    ];
    for (index, (row, optimizes, maintains, requested)) in rows.into_iter().enumerate() {
        let root = mod_root(&format!("mesh-transaction-{index}"));
        let source = root.join("Meshes/Actor.nif");
        write(&source, "original");
        let reserved = Arc::new(Mutex::new(false));
        let shared = SharedBackend::new(HookBackend {
            save: Some(Box::new({
                let (source, reserved) = (source.clone(), reserved.clone());
                move |path| {
                    *reserved.lock().unwrap() = path.is_file();
                    assert_sibling(path, &source);
                    assert_eq!(read(&source), "original");
                    std::fs::write(path, "saved mesh").unwrap();
                    true
                }
            })),
            ..HookBackend::default()
        });

        let run_result = run(&root, ExecutionMode::Apply, &requested, &shared);

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{row}");
        assert!(run_result.cleanup_failures().is_empty(), "{row}");
        let result = single_attempt(&run_result);
        assert!(result.succeeded(), "{row}: {result:?}");
        let backend = shared.backend();
        assert_eq!(backend.count("load_mesh"), 1, "{row}");
        assert_eq!(backend.count("optimize_mesh"), optimizes, "{row}");
        assert_eq!(
            backend.count("maintain_mesh_references"),
            maintains,
            "{row}"
        );
        assert_eq!(backend.count("save_mesh"), 1, "{row}");
        assert!(*reserved.lock().unwrap(), "{row}");
        assert_eq!(result.mutation_state(), MutationState::Committed, "{row}");
        assert_eq!(read(&source), "saved mesh", "{row}");
        assert!(!backend.saved.as_ref().unwrap().exists(), "{row}");
    }
}

/// Dry Run evaluates Mesh Reference Maintenance without staging or saving.
#[test]
fn dry_run_mesh_reference_maintenance_is_evaluated_without_saving() {
    let root = mod_root("dry-run-mesh-maintenance");
    let source = root.join("Meshes/Actor.nif");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend::default());

    let run_result = run(
        &root,
        ExecutionMode::DryRun,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::Succeeded);
    let result = single_attempt(&run_result);
    assert!(result.succeeded(), "{result:?}");
    assert_eq!(result.mutation_state(), MutationState::None);
    let backend = shared.backend();
    assert_eq!(backend.count("load_mesh"), 1);
    assert_eq!(backend.count("maintain_mesh_references"), 1);
    assert_eq!(backend.modes, [ExecutionMode::DryRun]);
    assert_eq!(backend.count("save_mesh"), 0);
    assert_eq!(read(&source), "original");
    assert!(!root.join(".cao-staging").exists());
}

/// An Animation converts through staging in Apply and only evaluates in Dry Run.
#[test]
fn an_animation_is_converted_through_staging_in_apply_and_only_evaluated_in_dry_run() {
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        let root = mod_root(&format!("animation-{mode:?}"));
        let source = root.join("Walk.hkx");
        write(&source, "original");
        let shared = SharedBackend::new(HookBackend::default());

        let run_result = run(
            &root,
            mode,
            &[RequestedWork::AnimationOptimization],
            &shared,
        );

        assert_eq!(run_result.outcome(), RunOutcome::Succeeded, "{mode:?}");
        assert!(run_result.cleanup_failures().is_empty(), "{mode:?}");
        let result = single_attempt(&run_result);
        assert!(result.succeeded(), "{mode:?}: {result:?}");
        let asset = &run_result.asset_attempts()[0].asset;
        let backend = shared.backend();
        assert_eq!(backend.count("optimize_animation"), 1);
        assert_eq!(backend.observed_path(), Some(asset.execution_path()));
        assert_eq!(backend.modes, [mode]);
        if mode == ExecutionMode::Apply {
            assert_eq!(result.mutation_state(), MutationState::Committed);
            assert_eq!(read(&source), "converted");
            let staged = backend.saved.as_ref().unwrap();
            assert_sibling(staged, &source);
            assert!(!staged.exists());
        } else {
            assert_eq!(result.mutation_state(), MutationState::None);
            assert_eq!(read(&source), "original");
            assert!(backend.saved.is_none(), "Dry Run gets no output path");
            assert!(!root.join(".cao-staging").exists());
        }
    }
}

#[test]
fn an_animation_failure_is_reported_with_its_service_detail() {
    let root = mod_root("animation-failure");
    let source = root.join("Walk.hkx");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        operation: HookOutcome::failed("synthetic animation failure"),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::AnimationOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    assert!(run_result.cleanup_failures().is_empty());
    let result = single_attempt(&run_result);
    assert_eq!(
        result.failure(),
        Some(AssetExecutionFailure::OperationFailed)
    );
    assert_eq!(result.service_detail(), "synthetic animation failure");
    assert_eq!(result.mutation_state(), MutationState::None);
    assert!(result.safe_to_continue());
    assert_eq!(read(&source), "original");
}

/// Contained Animation failures (a converter failure after writing partial
/// bytes, or a converter returning success with an empty staged file) preserve
/// the original and abandon their staged output before the attempt returns,
/// record and all, rather than leaving it to Safety Cleanup (audit CORE-6).
#[test]
fn every_contained_animation_outcome_preserves_the_original() {
    // (row, failure, category, operation)
    let rows = [
        (
            "partial output failure",
            AssetExecutionFailure::OperationFailed,
            ExecutionFailureCategory::Backend,
            "optimize_animation",
        ),
        (
            "empty output success",
            AssetExecutionFailure::SaveFailed,
            ExecutionFailureCategory::Filesystem,
            "save_animation",
        ),
    ];
    for (index, (row, failure, category, operation)) in rows.into_iter().enumerate() {
        let root = mod_root(&format!("animation-outcome-{index}"));
        let source = root.join("Walk.HKX");
        write(&source, "original");
        let shared = SharedBackend::new(HookBackend {
            animation: Some(Box::new(move |output| {
                let output = output.unwrap();
                if index == 0 {
                    std::fs::write(output, "partial").unwrap();
                    Err(AssetBackendError::Operation("converter failed".to_owned()))
                } else {
                    Ok(())
                }
            })),
            ..HookBackend::default()
        });
        let before_cleanup = Arc::new(Mutex::new(None));
        let sink = RecordingSink::on_first_record_of(RunPhase::SafetyCleanup, {
            let (root, shared, before_cleanup) =
                (root.clone(), shared.clone(), Arc::clone(&before_cleanup));
            move || {
                let staged = shared.backend().saved.clone().unwrap();
                *before_cleanup.lock().unwrap() = Some((staged.exists(), registered(&root)));
            }
        });

        let run_result = run_with_observations(
            &root,
            ExecutionMode::Apply,
            &[RequestedWork::AnimationOptimization],
            &shared,
            Some(&sink),
        );

        let staged = shared.backend().saved.clone().unwrap();
        assert_sibling(&staged, &source);
        let (existed_before_cleanup, registered_before_cleanup) = before_cleanup
            .lock()
            .unwrap()
            .expect("observed SafetyCleanup");
        assert!(!existed_before_cleanup, "{row}");
        // Only the run child is still registered before Safety Cleanup runs.
        assert_eq!(registered_before_cleanup, 1, "{row}");
        assert_eq!(
            run_result.outcome(),
            RunOutcome::CompletedWithFailures,
            "{row}"
        );
        assert!(
            run_result.cleanup_failures().is_empty(),
            "{row}: {:?}",
            run_result.cleanup_failures()
        );
        let result = single_attempt(&run_result);
        assert_eq!(read(&source), "original", "{row}");
        assert_eq!(result.mutation_state(), MutationState::None, "{row}");
        assert!(result.safe_to_continue(), "{row}");
        assert!(result.cleanup_failures().is_empty(), "{row}");
        assert_eq!(result.failure(), Some(failure), "{row}");
        assert_eq!(result.failure_category(), Some(category), "{row}");
        assert_eq!(result.operation(), operation, "{row}");
        assert_eq!(result.affected_path(), source, "{row}");
        assert_eq!(result.phase(), RunPhase::ProcessingAssets, "{row}");
    }
}

/// A panicking Animation converter is unsafe, preserves the original, and
/// Safety Cleanup removes the partial staged output.
#[test]
fn a_panicking_animation_converter_is_unsafe_and_preserves_the_original() {
    let root = mod_root("animation-panic");
    let source = root.join("Walk.HKX");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        animation: Some(Box::new(|output| {
            std::fs::write(output.unwrap(), "partial").unwrap();
            panic!("optimize_animation backend panicked")
        })),
        ..HookBackend::default()
    });

    let result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::AnimationOptimization],
        &shared,
    );

    assert_contained_panic(&result, "optimize_animation", &source);
    assert_eq!(read(&source), "original");
    let staged = shared.backend().saved.clone().unwrap();
    assert_sibling(&staged, &source);
    assert!(!staged.exists());
}

#[test]
fn an_execution_failure_never_rewrites_the_routing_decision() {
    let root = mod_root("routed-decision");
    let source = root.join("Meshes/Actor.nif");
    write(&source, "original");
    let shared = SharedBackend::new(HookBackend {
        operation: HookOutcome::failed("synthetic optimizer failure"),
        ..HookBackend::default()
    });

    let run_result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::StandardMeshOptimization],
        &shared,
    );

    assert_eq!(run_result.outcome(), RunOutcome::CompletedWithFailures);
    assert_eq!(run_result.asset_attempts().len(), 1);
    let attempt = &run_result.asset_attempts()[0];
    let routed = run_result
        .routing_ledger()
        .expect("run retains its Routing Ledger")
        .routed_assets_for(OptimizerTarget::Mesh)[0];
    assert_eq!(
        attempt.result.failure(),
        Some(AssetExecutionFailure::OperationFailed)
    );
    assert_eq!(&attempt.asset, routed);
    assert_eq!(attempt.asset.execution_path(), source);
    assert_eq!(attempt.asset.target(), OptimizerTarget::Mesh);
    assert_eq!(attempt.asset.execution_mode(), ExecutionMode::Apply);
    assert!(
        attempt
            .asset
            .operations()
            .contains(AssetOperation::Optimization)
    );
}

/// The child-process converter of [`a_conversion_killed_at_any_boundary_recovers_consistently`]:
/// it converts `textures/source.tga` through [`RunExecutor`] and, at the
/// boundary `CAO_CONVERSION_CHILD` names, reports and waits to be killed.
#[test]
fn conversion_crash_child() {
    let (Ok(boundary), Ok(root), Ok(report)) = (
        std::env::var("CAO_CONVERSION_CHILD"),
        std::env::var("CAO_CONVERSION_ROOT"),
        std::env::var("CAO_CONVERSION_REPORT"),
    ) else {
        return;
    };
    let root = PathBuf::from(root);
    let report = PathBuf::from(report);
    // Reports through a file renamed into place, then waits, bounded, for the kill.
    let pause = Arc::new(move || -> ! {
        let pending = report.with_extension("pending");
        std::fs::write(&pending, "paused").unwrap();
        std::fs::rename(&pending, &report).unwrap();
        std::thread::sleep(Duration::from_secs(60));
        panic!("the converter was not killed");
    });
    let during_save = boundary == "during-save";
    let before_removal = boundary == "before-source-removal";
    let source = root.join("textures/source.tga");
    // Held until the parent kills the child for `"before-source-removal"`.
    let source_lock = Arc::new(Mutex::new(None::<File>));
    let pause_saving = Arc::clone(&pause);
    let shared = SharedBackend::new(HookBackend {
        save: Some(Box::new({
            let (source, source_lock) = (source.clone(), Arc::clone(&source_lock));
            move |path| {
                let pause = &pause_saving;
                std::fs::write(path, if during_save { "partial" } else { "converted" }).unwrap();
                if during_save {
                    pause();
                }
                if before_removal {
                    // Hold a non-delete-sharing handle on the source so publication
                    // commits `source.dds` while `PinnedSource::remove_verified`
                    // fails, leaving `source.tga` intact until the kill.
                    let handle = Open::new(Access::READ_DATA, Share::READ)
                        .open(&source)
                        .unwrap();
                    *source_lock.lock().unwrap() = Some(handle);
                }
                true
            }
        })),
        ..HookBackend::default()
    });
    // Pause once ProcessingAssets records the completed attempt, while the run's
    // staging lock and `source_lock` are still alive and before Safety Cleanup.
    let sink = RecordingSink::with_hook({
        let (shared, boundary, pause, source_lock) = (
            shared.clone(),
            boundary.clone(),
            Arc::clone(&pause),
            Arc::clone(&source_lock),
        );
        move |observed| {
            let Observed::Phase(record) = observed else {
                return;
            };
            if record.phase() != RunPhase::ProcessingAssets
                || !record
                    .progress()
                    .is_some_and(|progress| progress.completed() == 1)
            {
                return;
            }
            let result = shared
                .backend()
                .finished
                .first()
                .cloned()
                .expect("attempt_finished ran");
            if before_removal {
                assert_eq!(
                    result.failure(),
                    Some(AssetExecutionFailure::SourceRemovalFailed)
                );
                assert_eq!(result.mutation_state(), MutationState::Committed);
            } else if boundary == "after-source-removal" {
                assert!(result.succeeded(), "{result:?}");
                assert_eq!(result.mutation_state(), MutationState::Committed);
            } else {
                panic!("unexpected boundary without pausing: {boundary}");
            }
            // Keep `source_lock` alive until the parent kills us.
            let _keep = &source_lock;
            pause()
        }
    });
    let run_result = run_with_observations(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        &shared,
        Some(&sink),
    );
    panic!(
        "expected {boundary} to pause before RunExecutor returned: outcome={:?}, failures={:?}",
        run_result.outcome(),
        run_result.failures()
    );
}

/// A converter process, killed when dropped so a failing parent never leaks it.
struct ConverterProcess(Child);

impl Drop for ConverterProcess {
    fn drop(&mut self) {
        // It may already have exited; either way it is gone afterwards.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A converter killed at any filesystem boundary leaves a tree the next run's
/// recovery makes consistent: no destination before the commit (a conversion
/// only ever publishes to a free name), the converted output after it, and the
/// source unless its removal had happened.
#[test]
fn a_conversion_killed_at_any_boundary_recovers_consistently() {
    // (boundary, destination after recovery, source survives)
    let rows = [
        ("during-save", None, true),
        ("before-source-removal", Some("converted"), true),
        ("after-source-removal", Some("converted"), false),
    ];
    for (boundary, destination_bytes, source_survives) in rows {
        let root = mod_root(&format!("conversion-crash-{boundary}"));
        let source = root.join("textures/source.tga");
        let destination = root.join("textures/source.dds");
        write(&source, "original");
        let report = root.with_extension("report");
        let output = root.with_extension("child-output");
        // Leftovers from an earlier run would satisfy the wait below; absence is fine.
        let _ = std::fs::remove_file(&report);
        let log = std::fs::File::create(&output).unwrap();
        let mut child = ConverterProcess(
            Command::new(std::env::current_exe().unwrap())
                .args(["conversion_crash_child", "--exact", "--test-threads=1"])
                .env("CAO_CONVERSION_CHILD", boundary)
                .env("CAO_CONVERSION_ROOT", &root)
                .env("CAO_CONVERSION_REPORT", &report)
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while !report.exists() {
            let exited = child.0.try_wait().unwrap();
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "{boundary}: the converter did not pause ({exited:?}):\n{}",
                std::fs::read_to_string(&output).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(child);

        // The next Apply run recovers leftover staging during Preparing.
        let recovery = run(
            &root,
            ExecutionMode::Apply,
            &[],
            &SharedBackend::new(HookBackend::default()),
        );
        assert_eq!(
            recovery.outcome(),
            RunOutcome::Succeeded,
            "{boundary}: {:?}",
            recovery.failures()
        );

        assert_eq!(
            std::fs::read_to_string(&destination).ok().as_deref(),
            destination_bytes,
            "{boundary}"
        );
        assert_eq!(source.exists(), source_survives, "{boundary}");
        if source_survives {
            assert_eq!(read(&source), "original", "{boundary}");
        }
        let expected: &[&str] = match (destination_bytes.is_some(), source_survives) {
            (true, true) => &["source.dds", "source.tga"],
            (true, false) => &["source.dds"],
            (false, _) => &["source.tga"],
        };
        assert_eq!(names(&root.join("textures")), expected, "{boundary}");
        assert!(
            names(&root.join(".cao-staging"))
                .iter()
                .all(|name| name == "owner.lock" || name == "ownership.manifest"),
            "{boundary}: {:?}",
            names(&root.join(".cao-staging"))
        );
    }
}

/// Audit CORE-2: an Asset with a second hard link, which a hardlink-deploying
/// mod manager makes of every file it deploys, is never replaced. Every
/// producer refuses it before anything loads or stages, in both modes, so a
/// Dry Run reports what Apply would: `Ineligible`, nothing changed, never
/// quarantined, and safe to continue.
#[test]
fn a_hard_linked_asset_is_ineligible_and_safe_to_continue() {
    // (row, file name, requested work, boundary, the backend call it precedes)
    let rows = [
        (
            "in-place Texture",
            "native.dds",
            RequestedWork::NativeTextureOptimization,
            "capture_texture_destination",
            "load_texture",
        ),
        (
            "converted Texture",
            "diffuse.tga",
            RequestedWork::NativeTextureOptimization,
            "pin_texture_source",
            "load_texture",
        ),
        (
            "Mesh",
            "actor.nif",
            RequestedWork::StandardMeshOptimization,
            "capture_mesh_destination",
            "load_mesh",
        ),
        (
            "Animation",
            "walk.hkx",
            RequestedWork::AnimationOptimization,
            "capture_animation_destination",
            "optimize_animation",
        ),
    ];
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        for (index, (row, name, work, boundary, call)) in rows.into_iter().enumerate() {
            let root = mod_root(&format!("hard-linked-{mode:?}-{index}"));
            let source = root.join(name);
            write(&source, "original");
            let alias = hard_link_elsewhere(&source, &root);
            let shared = SharedBackend::new(HookBackend::default());

            let run_result = run(&root, mode, &[work], &shared);

            let label = format!("{row} ({mode:?})");
            assert_eq!(
                run_result.outcome(),
                RunOutcome::CompletedWithFailures,
                "{label}"
            );
            assert!(run_result.cleanup_failures().is_empty(), "{label}");
            let result = single_attempt(&run_result);
            assert_eq!(
                result.failure(),
                Some(AssetExecutionFailure::Ineligible),
                "{label}: {result:?}"
            );
            assert_eq!(
                result.failure_category(),
                Some(ExecutionFailureCategory::Filesystem),
                "{label}"
            );
            assert_eq!(result.operation(), boundary, "{label}");
            assert_eq!(result.affected_path(), source, "{label}");
            assert!(
                result.service_detail().contains("more than one hard link"),
                "{label}: {}",
                result.service_detail()
            );
            assert_eq!(result.mutation_state(), MutationState::None, "{label}");
            assert!(result.safe_to_continue(), "{label}");
            assert_eq!(shared.backend().count(call), 0, "{label}");
            // Apply runs Quarantine automatically; the Asset stays in place
            // unquarantined and nothing was staged.
            assert_eq!(names(&root), [name], "{label}");
            assert_eq!(read(&source), "original", "{label}");
            assert_eq!(read(&alias), "original", "{label}");
        }
    }
}

/// Audit CORE-2: a file symlink inside the Mod Root, which discovery accepts
/// as work, is `Ineligible` too: publishing would replace the link rather
/// than the file it names. Skipped where this host cannot create symlinks.
#[test]
fn a_contained_file_symlink_is_ineligible_in_both_modes() {
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        let root = mod_root(&format!("file-symlink-{mode:?}"));
        let target = root.join("meshes").join("real.nif");
        write(&target, "original");
        let link = root.join("meshes").join("linked.nif");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            eprintln!("skipped: this host cannot create file symlinks");
            return;
        }
        // Both `real.nif` and `linked.nif` are routed; leaving `real.nif`
        // unchanged keeps it untouched while verifying `linked.nif` never loads.
        let shared = SharedBackend::new(HookBackend {
            operation: HookOutcome::Unchanged,
            ..HookBackend::default()
        });

        let run_result = run(
            &root,
            mode,
            &[RequestedWork::StandardMeshOptimization],
            &shared,
        );

        assert_eq!(
            run_result.outcome(),
            RunOutcome::CompletedWithFailures,
            "{mode:?}"
        );
        assert!(run_result.cleanup_failures().is_empty(), "{mode:?}");
        let result = attempt_for(&run_result, &link);
        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::Ineligible),
            "{mode:?}: {result:?}"
        );
        assert_eq!(result.operation(), "capture_mesh_destination", "{mode:?}");
        assert!(result.safe_to_continue(), "{mode:?}");
        assert_eq!(result.mutation_state(), MutationState::None, "{mode:?}");
        assert!(
            !shared.backend().loaded_paths.contains(&link),
            "{mode:?}: {:?}",
            shared.backend().loaded_paths
        );
        assert!(
            std::fs::symlink_metadata(&link).unwrap().is_symlink(),
            "{mode:?}"
        );
        assert_eq!(read(&target), "original", "{mode:?}");
        assert_eq!(names(&root.join("meshes")), ["linked.nif", "real.nif"]);
    }
}

/// Audit CORE-2: one hard-linked Mesh no longer ends an Apply run. Its
/// attempt is `Ineligible`, the run goes on to the next Mesh, and it
/// completes with failures rather than failing.
#[test]
fn a_hard_linked_mesh_does_not_stop_an_apply_run() {
    let root = mod_root("hard-linked-run");
    let linked = root.join("meshes").join("a.nif");
    let ordinary = root.join("meshes").join("b.nif");
    write(&linked, "original a");
    write(&ordinary, "original b");
    hard_link_elsewhere(&linked, &root);
    let backend = SharedBackend::new(HookBackend::default());

    let result = run(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::StandardMeshOptimization],
        &backend,
    );

    assert_eq!(
        result.outcome(),
        RunOutcome::CompletedWithFailures,
        "{:?}",
        result.failures()
    );
    assert_eq!(result.asset_attempts().len(), 2);
    assert_eq!(
        attempt_for(&result, &linked).failure(),
        Some(AssetExecutionFailure::Ineligible)
    );
    assert!(
        attempt_for(&result, &ordinary).succeeded(),
        "{:?}",
        attempt_for(&result, &ordinary)
    );
    assert_eq!(read(&linked), "original a");
    assert_eq!(read(&ordinary), "saved b.nif");
}

/// A fresh canonical Mod Root holding a Texture at each of `files` under
/// `textures/`.
fn texture_mod_root(name: &str, files: &[&str]) -> PathBuf {
    let root = mod_root(name);
    for file in files {
        write(&root.join("textures").join(file), "original");
    }
    root
}

/// Runs `factory`'s fake backend over `root` through the Run Executor with the
/// standard SSE profile (conversion preference off).
fn run_fake(
    root: &Path,
    mode: ExecutionMode,
    requested: &[RequestedWork],
    factory: FakeBackendFactory,
    observations: Option<&dyn RunObservationSink>,
) -> OptimizationRunResult {
    let toolset = Arc::new(ScriptedToolset::default().with_backend(factory));
    RunExecutor.execute(
        &common::request(mode, root, requested),
        RunServices {
            observations,
            configuration: Some(&*toolset_configuration(toolset)),
        },
        &CancellationToken::new(),
        create_run_id(),
    )
}

/// Every Run Diagnostic published to `sink`, in publication order.
fn published_diagnostics(sink: &RecordingSink) -> Vec<RunDiagnostic> {
    sink.observed()
        .into_iter()
        .filter_map(|observed| match observed {
            Observed::Diagnostic(diagnostic) => Some(diagnostic),
            _ => None,
        })
        .collect()
}

/// Wraps a [`FakeBackendFactory`] so its `create` call observes cancellation
/// during initialization while the caller's own run token stays uncancelled.
#[derive(Clone)]
struct CancellingBackendFactory(FakeBackendFactory);

impl AssetBackendFactory for CancellingBackendFactory {
    fn create(
        &mut self,
        _stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        self.0.create(&cancelled)
    }
}

#[test]
fn the_backend_is_created_once_on_the_first_routed_asset() {
    let root = texture_mod_root("attempt-lazy", &["first.dds", "second.dds"]);
    let factory = FakeBackendFactory::default();
    let creations = factory.creations.clone();
    let calls = factory.calls.clone();

    let result = run_fake(
        &root,
        ExecutionMode::DryRun,
        &[RequestedWork::NativeTextureOptimization],
        factory,
        None,
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    assert_eq!(result.asset_attempts().len(), 2);
    assert!(
        result
            .asset_attempts()
            .iter()
            .all(|attempt| attempt.result.succeeded())
    );
    assert_eq!(
        creations.load(Ordering::SeqCst),
        1,
        "the backend is created once and reused"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        ["optimize_texture first.dds", "optimize_texture second.dds"]
    );
}

/// Spec #546, user story 19: a run that routes no Asset never asks the
/// factory for a backend.
#[test]
fn a_run_with_nothing_to_process_creates_no_backend() {
    let root = texture_mod_root("attempt-nothing-to-process", &[]);
    write(&root.join("readme.txt"), "not an Asset");
    let factory = FakeBackendFactory::default();
    let (creations, calls) = (factory.creations.clone(), factory.calls.clone());

    let result = run_fake(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        factory,
        None,
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    assert!(result.asset_attempts().is_empty());
    assert_eq!(creations.load(Ordering::SeqCst), 0);
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn the_factory_diagnostics_are_handed_back_once_to_be_retained() {
    let root = texture_mod_root("attempt-diagnostics", &["first.dds", "second.dds"]);
    let unreadable = RunDiagnostic::new(
        RunDiagnosticCode::PluginUnreadable,
        RunPhase::ProcessingAssets,
        "The plugin's headparts cannot be read",
    )
    .with_path(root.join("broken.esp"));
    let factory = FakeBackendFactory {
        diagnostics: vec![unreadable.clone()],
        ..FakeBackendFactory::default()
    };
    let sink = RecordingSink::default();

    let result = run_fake(
        &root,
        ExecutionMode::DryRun,
        &[RequestedWork::NativeTextureOptimization],
        factory,
        Some(&sink),
    );

    assert_eq!(result.outcome(), RunOutcome::Succeeded);
    assert_eq!(result.asset_attempts().len(), 2);
    assert!(
        result
            .asset_attempts()
            .iter()
            .all(|attempt| attempt.result.succeeded())
    );
    assert_eq!(result.diagnostics(), std::slice::from_ref(&unreadable));
    assert_eq!(published_diagnostics(&sink), [unreadable]);
}

#[test]
fn cancellation_during_initialization_makes_no_attempt() {
    let root = texture_mod_root("attempt-cancelled", &["unloadable.dds"]);
    let factory = FakeBackendFactory::default();
    let calls = factory.calls.clone();
    let creations = factory.creations.clone();
    let finished = factory.finished.clone();
    let cancelling = CancellingBackendFactory(factory);
    let toolset =
        Arc::new(ScriptedToolset::default().with_backend_factory(move || cancelling.clone()));

    let result = RunExecutor.execute(
        &common::request(
            ExecutionMode::Apply,
            &root,
            &[RequestedWork::NativeTextureOptimization],
        ),
        RunServices {
            observations: None,
            configuration: Some(&*toolset_configuration(toolset)),
        },
        &CancellationToken::new(),
        create_run_id(),
    );

    assert_eq!(result.outcome(), RunOutcome::Cancelled);
    assert!(result.cancellation_observed());
    assert!(result.asset_attempts().is_empty());
    assert!(result.archive_finalization().is_none());
    assert_eq!(creations.load(Ordering::SeqCst), 1);
    assert!(result.diagnostics().is_empty());
    assert!(calls.lock().unwrap().is_empty());
    assert!(finished.lock().unwrap().is_empty());
    assert!(root.join("textures/unloadable.dds").exists());
    assert!(!root.join("textures/unloadable.dds.caobad").exists());
}

/// Spec #546, user story 23: the backend hears that an attempt finished with
/// the executor's own result, while the failed load is still in place, and
/// only then does Quarantine rename it.
#[test]
fn attempt_finished_is_delivered_before_quarantine() {
    let root = texture_mod_root("attempt-finished-before-quarantine", &["unloadable.dds"]);
    let source = root.join("textures/unloadable.dds");
    let factory = FakeBackendFactory::default();
    let finished = factory.finished.clone();

    let result = run_fake(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        factory,
        None,
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    let finished = finished.lock().unwrap();
    assert_eq!(finished.len(), 1, "{finished:?}");
    let notified = &finished[0];
    assert_eq!(notified.asset.execution_path(), source);
    assert_eq!(
        notified.result.failure(),
        Some(AssetExecutionFailure::LoadFailed)
    );
    assert_eq!(
        notified.result.mutation_state(),
        MutationState::None,
        "the notification carries the executor's result, not Quarantine's"
    );
    assert!(
        notified.source_present,
        "notified before Quarantine renamed it"
    );
    assert_eq!(result.asset_attempts().len(), 1);
    let attempt = &result.asset_attempts()[0].result;
    assert_eq!(attempt.failure(), Some(AssetExecutionFailure::LoadFailed));
    assert_eq!(attempt.mutation_state(), MutationState::Committed);
    assert!(!source.exists());
    assert!(root.join("textures/unloadable.dds.caobad").exists());
}

/// Audit BE-2: an Asset the backend could not read, as opposed to one whose
/// content it could not decode, fails as `ReadFailed` with the backend's
/// cause. Nothing says the file is corrupt, so Quarantine leaves it where it
/// is, nothing changes, and the run may continue.
#[test]
fn an_asset_that_cannot_be_read_is_never_quarantined() {
    let root = texture_mod_root("attempt-unreadable-left-alone", &["unreadable.dds"]);
    let source = root.join("textures/unreadable.dds");

    let result = run_fake(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        FakeBackendFactory::default(),
        None,
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    assert_eq!(result.asset_attempts().len(), 1);
    let attempt = &result.asset_attempts()[0].result;
    assert_eq!(attempt.failure(), Some(AssetExecutionFailure::ReadFailed));
    assert_eq!(attempt.operation(), "load_texture");
    assert!(
        attempt.service_detail().contains("cannot read"),
        "{}",
        attempt.service_detail()
    );
    assert_eq!(attempt.mutation_state(), MutationState::None);
    assert!(attempt.safe_to_continue());
    assert_eq!(read(&source), "original");
    assert!(!root.join("textures/unreadable.dds.caobad").exists());
}

/// Spec #546, user story 22: a factory failure, such as COM failing to
/// initialize, fails only the attempt that needed the backend, as an unsafe
/// Operation Failure with unknown mutation, and nothing panics.
#[test]
fn a_factory_error_is_contained_as_an_unsafe_operation_failure() {
    let root = texture_mod_root("attempt-factory-error", &["unloadable.dds"]);
    let source = root.join("textures/unloadable.dds");
    let factory = FakeBackendFactory {
        failure: Some("Failed to initialize COM".to_owned()),
        ..FakeBackendFactory::default()
    };
    let calls = factory.calls.clone();
    let finished = factory.finished.clone();

    let result = run_fake(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        factory,
        None,
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert!(result.archive_finalization().is_none());
    assert_eq!(result.asset_attempts().len(), 1);
    let attempt = &result.asset_attempts()[0].result;
    assert_eq!(
        attempt.failure(),
        Some(AssetExecutionFailure::BackendException)
    );
    assert_eq!(attempt.mutation_state(), MutationState::PartialOrUnknown);
    assert!(!attempt.safe_to_continue());
    assert_eq!(attempt.affected_path(), source);
    assert!(
        attempt.message().contains("Failed to initialize COM"),
        "{}",
        attempt.message()
    );
    assert!(result.diagnostics().is_empty());
    assert!(calls.lock().unwrap().is_empty(), "no backend existed");
    assert!(finished.lock().unwrap().is_empty(), "no backend existed");
    assert!(
        source.exists(),
        "no backend loaded the Asset, so nothing is quarantined"
    );
    assert!(!root.join("textures/unloadable.dds.caobad").exists());
}

/// Spec #546 review: the Run Diagnostics a factory observed before it failed,
/// such as a plugin its Headpart Mesh scan could not read, are still handed
/// back to be retained alongside the contained failure.
#[test]
fn a_factory_error_still_hands_back_its_diagnostics() {
    let root = texture_mod_root("attempt-factory-error-diagnostics", &["first.dds"]);
    let unreadable = RunDiagnostic::new(
        RunDiagnosticCode::PluginUnreadable,
        RunPhase::ProcessingAssets,
        "The plugin's headparts cannot be read",
    )
    .with_path(root.join("broken.esp"));
    let factory = FakeBackendFactory {
        diagnostics: vec![unreadable.clone()],
        failure: Some("Failed to initialize COM".to_owned()),
        ..FakeBackendFactory::default()
    };
    let sink = RecordingSink::default();

    let result = run_fake(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        factory,
        Some(&sink),
    );

    assert_eq!(result.outcome(), RunOutcome::Failed);
    assert_eq!(result.asset_attempts().len(), 1);
    let attempt = &result.asset_attempts()[0].result;
    assert_eq!(
        attempt.failure(),
        Some(AssetExecutionFailure::BackendException)
    );
    assert_eq!(result.diagnostics(), std::slice::from_ref(&unreadable));
    assert_eq!(published_diagnostics(&sink), [unreadable]);
}

type TargetStep =
    Box<dyn FnMut(&Path, &mut ExecutionTarget<'_>) -> Result<(), AssetBackendError> + Send>;

/// Minimal closure-backed backend for driving [`ExecutionTarget::write_staged`]
/// through [`RunExecutor`].
#[derive(Clone)]
struct StagedWriteBackend(Arc<Mutex<TargetStep>>);

impl StagedWriteBackend {
    fn new(
        step: impl FnMut(&Path, &mut ExecutionTarget<'_>) -> Result<(), AssetBackendError>
        + Send
        + 'static,
    ) -> Self {
        Self(Arc::new(Mutex::new(Box::new(step))))
    }
}

impl AssetBackendFactory for StagedWriteBackend {
    fn create(
        &mut self,
        _stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        Ok(BackendCreation::Created {
            backend: Box::new(self.clone()),
            diagnostics: Vec::new(),
        })
    }
}

impl AssetExecutionBackend for StagedWriteBackend {
    fn optimize_texture(
        &mut self,
        path: &Path,
        _variant: TextureVariant,
        _operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        (self.0.lock().unwrap())(path, target)
    }

    fn optimize_mesh(
        &mut self,
        path: &Path,
        _variant: MeshVariant,
        _operations: AssetOperations,
        _mod_root: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        (self.0.lock().unwrap())(path, target)
    }

    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        (self.0.lock().unwrap())(path, target)
    }
}

fn run_staged_write(
    root: &Path,
    mode: ExecutionMode,
    requested: &[RequestedWork],
    backend: StagedWriteBackend,
) -> OptimizationRunResult {
    let toolset = ScriptedToolset::default().with_backend_factory(move || backend.clone());
    RunExecutor.execute(
        &common::request(mode, root, requested),
        RunServices {
            observations: None,
            configuration: Some(&*converting_configuration(Arc::new(toolset))),
        },
        &CancellationToken::new(),
        create_run_id(),
    )
}

#[test]
fn write_staged_commits_in_apply_and_is_a_no_op_in_dry_run() {
    for mode in [ExecutionMode::Apply, ExecutionMode::DryRun] {
        let root = mod_root(&format!("write-staged-{mode:?}"));
        let source = root.join("native.dds");
        write(&source, "original");

        let result = run_staged_write(
            &root,
            mode,
            &[RequestedWork::NativeTextureOptimization],
            StagedWriteBackend::new(|_, target| target.write_staged(b"optimized payload")),
        );

        assert_eq!(result.outcome(), RunOutcome::Succeeded, "{mode:?}");
        assert!(result.cleanup_failures().is_empty(), "{mode:?}");
        let attempt = single_attempt(&result);
        assert!(attempt.succeeded(), "{mode:?}: {attempt:?}");
        if mode == ExecutionMode::Apply {
            assert_eq!(attempt.mutation_state(), MutationState::Committed);
            assert_eq!(read(&source), "optimized payload");
        } else {
            assert_eq!(attempt.mutation_state(), MutationState::None);
            assert_eq!(read(&source), "original");
            assert!(!root.join(".cao-staging").exists());
        }
    }
}

#[test]
fn write_staged_runs_animation_deferred_ineligibility_probe_in_dry_run() {
    let root = mod_root("write-staged-dry-run-animation-ineligible");
    let source = root.join("Walk.hkx");
    write(&source, "original");
    let _alias = hard_link_elsewhere(&source, &root);

    let result = run_staged_write(
        &root,
        ExecutionMode::DryRun,
        &[RequestedWork::AnimationOptimization],
        StagedWriteBackend::new(|_, target| target.write_staged(b"converted")),
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    let attempt = single_attempt(&result);
    assert_eq!(attempt.failure(), Some(AssetExecutionFailure::Ineligible));
    assert_eq!(attempt.mutation_state(), MutationState::None);
    assert!(!root.join(".cao-staging").exists());
    assert_eq!(read(&source), "original");
}

#[test]
fn write_staged_empty_bytes_is_rejected_as_save_failed() {
    let root = mod_root("write-staged-empty");
    let source = root.join("native.dds");
    write(&source, "original");

    let result = run_staged_write(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        StagedWriteBackend::new(|_, target| target.write_staged(&[])),
    );

    assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
    assert!(result.cleanup_failures().is_empty());
    let attempt = single_attempt(&result);
    assert_eq!(attempt.failure(), Some(AssetExecutionFailure::SaveFailed));
    assert_eq!(attempt.mutation_state(), MutationState::None);
    assert!(attempt.safe_to_continue());
    assert_eq!(read(&source), "original");
    assert_eq!(names(&root), [".cao-staging", "native.dds"]);
}

#[test]
fn write_staged_rejects_repeat_writes_even_after_empty_write() {
    for (label, first) in [
        ("non-empty", b"first".as_slice()),
        ("empty", b"".as_slice()),
    ] {
        let root = mod_root(&format!("write-staged-repeat-{label}"));
        let source = root.join("native.dds");
        write(&source, "original");
        let first = first.to_vec();

        let result = run_staged_write(
            &root,
            ExecutionMode::Apply,
            &[RequestedWork::NativeTextureOptimization],
            StagedWriteBackend::new(move |_, target| {
                target.write_staged(&first)?;
                target.write_staged(b"second")
            }),
        );

        assert_eq!(
            result.outcome(),
            RunOutcome::CompletedWithFailures,
            "{label}"
        );
        assert!(result.cleanup_failures().is_empty(), "{label}");
        let attempt = single_attempt(&result);
        assert_eq!(
            attempt.failure(),
            Some(AssetExecutionFailure::SaveFailed),
            "{label}"
        );
        assert!(
            attempt.service_detail().contains("already written"),
            "{label}: unexpected Save detail `{}`",
            attempt.service_detail()
        );
        assert_eq!(attempt.mutation_state(), MutationState::None, "{label}");
        assert!(attempt.safe_to_continue(), "{label}");
        assert_eq!(read(&source), "original", "{label}");
        assert_eq!(names(&root), [".cao-staging", "native.dds"], "{label}");
    }
}

#[test]
fn write_staged_propagates_staging_aborted_as_staging_failed() {
    let root = mod_root("write-staged-staging-aborted");
    let source = root.join("native.dds");
    let moved = root.join("moved-native.dds");
    write(&source, "original");
    let observed_aborted = Arc::new(Mutex::new(false));

    let result = run_staged_write(
        &root,
        ExecutionMode::Apply,
        &[RequestedWork::NativeTextureOptimization],
        StagedWriteBackend::new({
            let (source, moved, observed_aborted) =
                (source.clone(), moved.clone(), Arc::clone(&observed_aborted));
            move |_, target| {
                // Replace the captured destination so write_staged's internal
                // stage() aborts.
                std::fs::rename(&source, &moved).unwrap();
                std::fs::write(&source, "newcomer").unwrap();
                let err = target.write_staged(b"optimized").unwrap_err();
                *observed_aborted.lock().unwrap() =
                    matches!(err, AssetBackendError::StagingAborted);
                Err(err)
            }
        }),
    );

    assert!(*observed_aborted.lock().unwrap());
    assert!(result.cleanup_failures().is_empty());
    let attempt = single_attempt(&result);
    assert_eq!(
        attempt.failure(),
        Some(AssetExecutionFailure::StagingFailed)
    );
    assert_eq!(attempt.operation(), "stage_texture");
    assert_eq!(attempt.mutation_state(), MutationState::None);
    assert!(
        attempt
            .service_detail()
            .contains("changed after input capture"),
        "unexpected staging detail `{}`",
        attempt.service_detail()
    );
    assert_eq!(read(&source), "newcomer");
    assert_eq!(read(&moved), "original");
}

#[test]
fn write_staged_rejects_locked_or_non_ordinary_staged_sibling_as_save_failed() {
    #[derive(Clone, Copy)]
    enum Tamper {
        Locked,
        HardLinked,
        Junction,
    }
    for (label, tamper) in [
        ("locked", Tamper::Locked),
        ("hard-linked", Tamper::HardLinked),
        ("junction", Tamper::Junction),
    ] {
        let root = mod_root(&format!("write-staged-{label}"));
        let source = root.join("native.dds");
        let junction_target = root.join("junction-target");
        write(&source, "original");
        if matches!(tamper, Tamper::Junction) {
            std::fs::create_dir(&junction_target).unwrap();
        }
        let staged_path = Arc::new(Mutex::new(None::<PathBuf>));

        let result = run_staged_write(
            &root,
            ExecutionMode::Apply,
            &[RequestedWork::NativeTextureOptimization],
            StagedWriteBackend::new({
                let (root, junction_target, staged_path) = (
                    root.clone(),
                    junction_target.clone(),
                    Arc::clone(&staged_path),
                );
                move |_, target| {
                    let staged = target
                        .stage()?
                        .expect("Apply stages a sibling")
                        .to_path_buf();
                    *staged_path.lock().unwrap() = Some(staged.clone());
                    match tamper {
                        Tamper::Locked => {
                            let holder =
                                Open::new(Access::READ, Share::NONE).open(&staged).unwrap();
                            let err = target.write_staged(b"optimized").unwrap_err();
                            assert!(matches!(err, AssetBackendError::Save(_)), "{err:?}");
                            drop(holder);
                            Err(err)
                        }
                        Tamper::HardLinked => {
                            let alias = root.join("staged-alias");
                            std::fs::hard_link(&staged, &alias).unwrap();
                            let err = target.write_staged(b"optimized").unwrap_err();
                            assert!(matches!(err, AssetBackendError::Save(_)), "{err:?}");
                            assert_eq!(std::fs::read(&staged).unwrap(), b"");
                            std::fs::remove_file(&alias).unwrap();
                            Err(err)
                        }
                        Tamper::Junction => {
                            std::fs::remove_file(&staged).unwrap();
                            junction(&staged, &junction_target);
                            let err = target.write_staged(b"optimized").unwrap_err();
                            assert!(matches!(err, AssetBackendError::Save(_)), "{err:?}");
                            assert!(
                                std::fs::read_dir(&junction_target)
                                    .unwrap()
                                    .next()
                                    .is_none(),
                                "junction target must stay empty"
                            );
                            Err(err)
                        }
                    }
                }
            }),
        );

        assert_eq!(
            result.outcome(),
            RunOutcome::CompletedWithFailures,
            "{label}"
        );
        let attempt = single_attempt(&result);
        assert_eq!(
            attempt.failure(),
            Some(AssetExecutionFailure::SaveFailed),
            "{label}"
        );
        assert_eq!(attempt.operation(), "save_texture", "{label}");
        let staged = staged_path.lock().unwrap().clone().unwrap();
        let detail = attempt.service_detail();
        match tamper {
            Tamper::Locked => {
                assert!(
                    detail.contains("Open staged file")
                        && detail.contains(&staged.display().to_string())
                        && detail.contains("os error 32"),
                    "{label}: expected sharing-violation detail naming staged file, got `{detail}`"
                );
            }
            Tamper::HardLinked => {
                assert_eq!(
                    detail, "Staged write requires an ordinary empty staged file.",
                    "{label}"
                );
            }
            Tamper::Junction => {
                assert!(
                    detail.contains("Open staged file")
                        && detail.contains(&staged.display().to_string())
                        && detail.contains("os error 5"),
                    "{label}: expected access-denied detail naming staged file, got `{detail}`"
                );
            }
        }
        assert_eq!(attempt.mutation_state(), MutationState::None, "{label}");
        assert!(attempt.safe_to_continue(), "{label}");
        assert_eq!(read(&source), "original", "{label}");

        if matches!(tamper, Tamper::Junction) {
            assert_eq!(result.cleanup_failures().len(), 1, "{label}");
            std::fs::remove_dir(&staged).unwrap();
        } else {
            assert!(result.cleanup_failures().is_empty(), "{label}");
            assert_eq!(names(&root), [".cao-staging", "native.dds"], "{label}");
        }
    }
}

#[test]
fn write_staged_swallowed_save_error_fails_without_publishing() {
    #[derive(Clone, Copy)]
    enum SwallowedFailure {
        PrepopulatedStagedFile,
        RepeatWrite,
    }

    let cases = [
        (
            "texture-non-empty",
            "native.dds",
            RequestedWork::NativeTextureOptimization,
            "save_texture",
            SwallowedFailure::PrepopulatedStagedFile,
            "ordinary empty staged file",
        ),
        (
            "texture-repeat",
            "native.dds",
            RequestedWork::NativeTextureOptimization,
            "save_texture",
            SwallowedFailure::RepeatWrite,
            "already written",
        ),
        (
            "mesh-non-empty",
            "mesh.nif",
            RequestedWork::StandardMeshOptimization,
            "save_mesh",
            SwallowedFailure::PrepopulatedStagedFile,
            "ordinary empty staged file",
        ),
        (
            "animation-repeat",
            "Walk.hkx",
            RequestedWork::AnimationOptimization,
            "save_animation",
            SwallowedFailure::RepeatWrite,
            "already written",
        ),
    ];

    for (label, file_name, work, expected_operation, failure, expected_detail) in cases {
        let root = mod_root(&format!("write-staged-swallowed-{label}"));
        let source = root.join(file_name);
        write(&source, "original");

        let result = run_staged_write(
            &root,
            ExecutionMode::Apply,
            &[work],
            StagedWriteBackend::new(move |_, target| {
                let err = match failure {
                    SwallowedFailure::PrepopulatedStagedFile => {
                        let staged = target
                            .stage()?
                            .expect("Apply stages a sibling")
                            .to_path_buf();
                        // Simulate pre-existing / partial bytes on disk so
                        // `usable_output` would falsely accept the file if the
                        // executor tried to publish it.
                        std::fs::write(&staged, b"partial invalid bytes").unwrap();
                        target.write_staged(b"optimized").unwrap_err()
                    }
                    SwallowedFailure::RepeatWrite => {
                        target.write_staged(b"first payload")?;
                        target.write_staged(b"second payload").unwrap_err()
                    }
                };
                assert!(
                    matches!(err, AssetBackendError::Save(_)),
                    "{label}: {err:?}"
                );
                // Mistakenly swallow Err(Save) and return Ok(()).
                Ok(())
            }),
        );

        assert_eq!(
            result.outcome(),
            RunOutcome::CompletedWithFailures,
            "{label}"
        );
        assert!(result.cleanup_failures().is_empty(), "{label}");
        let attempt = single_attempt(&result);
        assert_eq!(
            attempt.failure(),
            Some(AssetExecutionFailure::SaveFailed),
            "{label}"
        );
        assert_eq!(attempt.operation(), expected_operation, "{label}");
        assert!(
            attempt.service_detail().contains(expected_detail),
            "{label}: unexpected detail `{}`",
            attempt.service_detail()
        );
        assert_eq!(attempt.mutation_state(), MutationState::None, "{label}");
        assert!(attempt.safe_to_continue(), "{label}");
        assert_eq!(read(&source), "original", "{label}");
        assert_eq!(names(&root), [".cao-staging", file_name], "{label}");
    }
}
