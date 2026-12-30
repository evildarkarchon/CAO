//! Asset execution: the Asset Execution Backend seam and the Asset Executor.
//!
//! The executor carries a Routed Asset's facts to one backend without
//! reclassifying it, and reports one Operation Failure shape for every
//! unsuccessful attempt.
//!
//! Apply-mode persistence goes through staged publication under the run's
//! Temporary Ownership: the executor captures Texture and Mesh destinations
//! before calling the backend (and defers Animation capture until the backend
//! requests staging), lazily allocates a durable staged sibling through
//! [`ExecutionTarget::write_staged`] (or [`ExecutionTarget::stage`] for
//! subprocess-based Animation conversion), and publishes it with `Replace`. The
//! publication result's mutation fact becomes the attempt's. Dry Run never
//! stages anything.
//!
//! A Texture conversion is the one producer whose output is a different file
//! from its input, and it never replaces: when a file already stands at its
//! DDS destination the attempt completes without touching either file (see
//! `conversion_withheld`), and otherwise it publishes with `NoReplace`.
//!
//! Quarantine is the post-attempt step that, in Apply, renames
//! a Texture or Mesh whose content the backend cannot decode to `.caobad`. One
//! it could not read at all ([`LoadFailure`]) is left where it is.

use std::fmt;
use std::fs::File;
use std::io::{BufRead as _, Read};
use std::path::{Path, PathBuf};

use cao_winfs::{
    Access, FileFacts, FileIdentity, Open, RenameMode, Share, delete_by_handle, rename_by_handle,
};

use crate::attempt::{AttemptOutcome, CompletedMutation, OperationFailure};
use crate::routing::{
    AssetIdentity, AssetOperation, AssetOperations, ExecutionMode, MeshVariant, OptimizerTarget,
    RoutedAsset, TextureVariant,
};
use crate::run::{
    PublicationPolicy, PublicationReceipt, PublicationResult, PublicationState, PublicationTarget,
    RunFailure, RunPhase, StagingError, TemporaryArtifactRegistry,
};
use crate::run::{fingerprint, ineligibility, probe_ineligibility};

/// Filesystem effects on durable Assets, excluding registry-owned temporary bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum MutationState {
    #[default]
    None,
    Committed,
    PartialOrUnknown,
}

/// Closed failure categories, reported without rewriting the Routing Decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssetExecutionFailure {
    IdentityMismatch,
    /// The backend read the Asset and cannot decode its content; Apply
    /// quarantines it.
    LoadFailed,
    /// The backend could not read the Asset, or ran out of memory decoding
    /// it, so nothing is known about its content. It is never quarantined,
    /// and the run may continue.
    ReadFailed,
    OperationFailed,
    SaveFailed,
    SourceRemovalFailed,
    StagingFailed,
    /// The Asset is a link or a hard-linked file, which CAO never replaces.
    /// Found before anything is staged, in Apply and in Dry Run alike, so
    /// nothing changed: it is never quarantined, and the run may continue.
    Ineligible,
    CommitFailed,
    /// The backend panicked, or failed in a way that leaves mutation unknown.
    BackendException,
    CleanupFailed,
}

/// Stable boundary categories, so adapters never parse backend diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionFailureCategory {
    Backend,
    Filesystem,
    Contract,
}

/// Why a backend could not load an Asset, which decides whether Apply
/// quarantines it.
///
/// Quarantine renames the user's file, so it is kept for files whose content
/// is the problem. A file that merely could not be read this time, because
/// another program holds it or access is denied, is left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadFailure {
    /// The file could not be read, or decoding it ran out of memory: nothing
    /// is known about its content. The attempt fails with
    /// [`AssetExecutionFailure::ReadFailed`], is never quarantined, and the
    /// run may continue.
    Unreadable(String),
    /// The file was read and its content cannot be decoded. The attempt fails
    /// with [`AssetExecutionFailure::LoadFailed`], which Apply quarantines.
    Undecodable(String),
}

impl LoadFailure {
    /// The backend's detail, which becomes the attempt's service detail.
    pub fn detail(&self) -> &str {
        match self {
            Self::Unreadable(detail) | Self::Undecodable(detail) => detail,
        }
    }
}

/// Marker returned by [`ExecutionTarget::stage`] when destination capture or
/// staging failed.
///
/// The executor already recorded the exact failure inside [`ExecutionTarget`];
/// backends propagate this via `?` into [`AssetBackendError::StagingAborted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageAborted(());

impl fmt::Display for StageAborted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("staging aborted by executor")
    }
}

impl std::error::Error for StageAborted {}

/// Failure reported by an [`AssetExecutionBackend`] during one Asset attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetBackendError {
    /// Failed to read or decode the Asset's source bytes.
    Load(LoadFailure),
    /// Failed to evaluate whether an Animation needs optimization.
    Evaluation(String),
    /// Failed while optimizing the Asset.
    Operation(String),
    /// Failed during Mesh Reference Maintenance.
    ReferenceMaintenance(String),
    /// Failed to encode or write the Asset's staged output.
    Save(String),
    /// Destination capture or staging aborted inside [`ExecutionTarget::stage`]
    /// or [`ExecutionTarget::write_staged`].
    StagingAborted,
}

impl From<StageAborted> for AssetBackendError {
    fn from(_: StageAborted) -> Self {
        Self::StagingAborted
    }
}

impl From<LoadFailure> for AssetBackendError {
    fn from(failure: LoadFailure) -> Self {
        Self::Load(failure)
    }
}

impl fmt::Display for AssetBackendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(failure) => formatter.write_str(failure.detail()),
            Self::Evaluation(detail)
            | Self::Operation(detail)
            | Self::ReferenceMaintenance(detail)
            | Self::Save(detail) => formatter.write_str(detail),
            Self::StagingAborted => formatter.write_str("staging aborted by executor"),
        }
    }
}

impl std::error::Error for AssetBackendError {}

/// Per-attempt execution handle passed to an [`AssetExecutionBackend`].
///
/// Reports the attempt's [`ExecutionMode`] and lazily stages durable output
/// through [`Self::write_staged`] (exclusive in-process writes) or
/// [`Self::stage`] (for external subprocesses that require a path argument).
/// Temporary Ownership, destination capture, and staging errors remain private
/// to the Asset Executor.
pub struct ExecutionTarget<'a> {
    mode: ExecutionMode,
    state: TargetState<'a>,
}

enum TargetState<'a> {
    /// Dry Run with no deferred probe (Texture, Mesh, or already-probed Animation).
    DryRunReady,
    /// Dry Run for Animation: defers `probe_ineligibility` until `stage()` is called.
    DryRunAnimation {
        path: &'a Path,
        destination: PathBuf,
    },
    /// Apply with a pre-captured destination (Texture or Mesh).
    ApplyCaptured {
        artifacts: &'a mut TemporaryArtifactRegistry,
        target: PublicationTarget,
        kind: &'static str,
        stage_boundary: &'static str,
        stage_path: PathBuf,
    },
    /// Apply for Animation: defers destination capture and staging until `stage()` is called.
    ApplyDeferredAnimation {
        artifacts: &'a mut TemporaryArtifactRegistry,
        root: PathBuf,
        destination: PathBuf,
        path: &'a Path,
    },
    /// Apply after `stage()` succeeded once.
    Staged {
        receipt: PublicationReceipt,
        staged: PathBuf,
        write_state: StagedWriteState,
    },
    /// `stage()` failed during deferred probe, capture, or staging.
    Aborted(AssetExecutionResult),
}

enum StagedWriteState {
    NotWritten,
    Written,
    /// A `write_staged` call failed (open/verify/write or repeat write);
    /// keeps the first concrete error so even a backend that ignores `Err(Save)`
    /// cannot publish invalid or partial staged bytes.
    Failed(String),
}

enum TargetFinish {
    NotStaged,
    Staged(PublicationReceipt, PathBuf),
    WriteFailed(PublicationReceipt, PathBuf, String),
    Aborted(AssetExecutionResult),
}

impl<'a> ExecutionTarget<'a> {
    fn dry_run() -> Self {
        Self {
            mode: ExecutionMode::DryRun,
            state: TargetState::DryRunReady,
        }
    }

    fn dry_run_animation(path: &'a Path, destination: PathBuf) -> Self {
        Self {
            mode: ExecutionMode::DryRun,
            state: TargetState::DryRunAnimation { path, destination },
        }
    }

    fn apply_captured(
        artifacts: &'a mut TemporaryArtifactRegistry,
        target: PublicationTarget,
        kind: &'static str,
        stage_boundary: &'static str,
        stage_path: PathBuf,
    ) -> Self {
        Self {
            mode: ExecutionMode::Apply,
            state: TargetState::ApplyCaptured {
                artifacts,
                target,
                kind,
                stage_boundary,
                stage_path,
            },
        }
    }

    fn apply_deferred_animation(
        artifacts: &'a mut TemporaryArtifactRegistry,
        root: PathBuf,
        destination: PathBuf,
        path: &'a Path,
    ) -> Self {
        Self {
            mode: ExecutionMode::Apply,
            state: TargetState::ApplyDeferredAnimation {
                artifacts,
                root,
                destination,
                path,
            },
        }
    }

    /// The attempt's execution mode.
    pub fn mode(&self) -> ExecutionMode {
        self.mode
    }

    /// Requests a writable staged output path for this attempt.
    ///
    /// In Dry Run this stages nothing and returns `Ok(None)` (running
    /// Animation's deferred ineligibility probe first). In Apply this stages
    /// once and returns `Ok(Some(path))`; subsequent calls are idempotent and
    /// return the same staged path.
    ///
    /// # Errors
    /// [`StageAborted`] when deferred ineligibility probing, destination
    /// capture, or staging fails. Propagate it via `?` so the executor
    /// returns the recorded failure.
    pub fn stage(&mut self) -> Result<Option<&Path>, StageAborted> {
        if matches!(
            self.state,
            TargetState::DryRunAnimation { .. }
                | TargetState::ApplyCaptured { .. }
                | TargetState::ApplyDeferredAnimation { .. }
        ) {
            let previous = std::mem::replace(&mut self.state, TargetState::DryRunReady);
            match previous {
                TargetState::DryRunAnimation { path, destination } => {
                    if let Some(error) = probe_ineligibility(&destination) {
                        self.state = TargetState::Aborted(capture_failed(
                            "Animation",
                            "capture_animation_destination",
                            path,
                            &error,
                        ));
                    }
                }
                TargetState::ApplyCaptured {
                    artifacts,
                    target,
                    kind,
                    stage_boundary,
                    stage_path,
                } => match artifacts.stage_file_for_publication(target) {
                    Ok(receipt) => {
                        let staged = receipt
                            .path()
                            .expect("the registry outlives this attempt")
                            .to_path_buf();
                        self.state = TargetState::Staged {
                            receipt,
                            staged,
                            write_state: StagedWriteState::NotWritten,
                        };
                    }
                    Err(error) => {
                        self.state = TargetState::Aborted(staging_failed(
                            kind,
                            stage_boundary,
                            &stage_path,
                            MutationState::None,
                            &error,
                        ));
                    }
                },
                TargetState::ApplyDeferredAnimation {
                    artifacts,
                    root,
                    destination,
                    path,
                } => match artifacts.capture_publication_target(&root, &destination) {
                    Ok(target) => match artifacts.stage_file_for_publication(target) {
                        Ok(receipt) => {
                            let staged = receipt
                                .path()
                                .expect("the registry outlives this attempt")
                                .to_path_buf();
                            self.state = TargetState::Staged {
                                receipt,
                                staged,
                                write_state: StagedWriteState::NotWritten,
                            };
                        }
                        Err(error) => {
                            self.state = TargetState::Aborted(staging_failed(
                                "Animation",
                                "stage_animation",
                                path,
                                MutationState::None,
                                &error,
                            ));
                        }
                    },
                    Err(error) => {
                        self.state = TargetState::Aborted(capture_failed(
                            "Animation",
                            "capture_animation_destination",
                            path,
                            &error,
                        ));
                    }
                },
                TargetState::DryRunReady | TargetState::Staged { .. } | TargetState::Aborted(_) => {
                    unreachable!("checked above")
                }
            }
        }

        match &self.state {
            TargetState::DryRunReady => Ok(None),
            TargetState::Staged { staged, .. } => Ok(Some(staged.as_path())),
            TargetState::Aborted(_) => Err(StageAborted(())),
            TargetState::DryRunAnimation { .. }
            | TargetState::ApplyCaptured { .. }
            | TargetState::ApplyDeferredAnimation { .. } => unreachable!("transitioned above"),
        }
    }

    /// Writes `bytes` exclusively into this attempt's staged sibling, lazily
    /// staging it in Apply.
    ///
    /// In Dry Run this stages and writes nothing, returning `Ok(())` (running
    /// Animation's deferred ineligibility probe first if invoked on an
    /// Animation target). In Apply it stages once, opens the staged file
    /// exclusively without following reparse points, verifies it is ordinary,
    /// single-link, and empty, writes `bytes`, and closes the handle before
    /// returning. A second call on the same target is rejected even if the
    /// first call wrote zero bytes, and any failed write marks the staged
    /// sibling unpublishable so the executor abandons it even if a backend
    /// ignores the returned error.
    ///
    /// # Errors
    /// [`AssetBackendError::StagingAborted`] if staging or deferred
    /// ineligibility probing failed, or [`AssetBackendError::Save`] if the
    /// target was already written or opening, verifying, or writing the staged
    /// file failed.
    pub fn write_staged(&mut self, bytes: &[u8]) -> Result<(), AssetBackendError> {
        if self.stage()?.is_none() {
            return Ok(());
        }
        match &mut self.state {
            TargetState::Staged {
                receipt,
                write_state,
                ..
            } => match write_state {
                StagedWriteState::NotWritten => match receipt.write_all(bytes) {
                    Ok(()) => {
                        *write_state = StagedWriteState::Written;
                        Ok(())
                    }
                    Err(error) => {
                        let detail = error.to_string();
                        *write_state = StagedWriteState::Failed(detail.clone());
                        Err(AssetBackendError::Save(detail))
                    }
                },
                StagedWriteState::Written => {
                    let detail = "Staged output was already written for this attempt.".to_owned();
                    *write_state = StagedWriteState::Failed(detail.clone());
                    Err(AssetBackendError::Save(detail))
                }
                StagedWriteState::Failed(_) => Err(AssetBackendError::Save(
                    "Staged output was already written for this attempt.".to_owned(),
                )),
            },
            _ => unreachable!("stage() returned Some"),
        }
    }

    fn abandon_if_staged(&mut self) {
        if let TargetState::Staged {
            receipt, staged, ..
        } = std::mem::replace(&mut self.state, TargetState::DryRunReady)
        {
            abandon(receipt, &staged);
        }
    }

    fn finish(self) -> TargetFinish {
        match self.state {
            TargetState::Staged {
                receipt,
                staged,
                write_state: StagedWriteState::Failed(detail),
            } => TargetFinish::WriteFailed(receipt, staged, detail),
            TargetState::Staged {
                receipt, staged, ..
            } => TargetFinish::Staged(receipt, staged),
            TargetState::Aborted(result) => TargetFinish::Aborted(result),
            TargetState::DryRunReady
            | TargetState::DryRunAnimation { .. }
            | TargetState::ApplyCaptured { .. }
            | TargetState::ApplyDeferredAnimation { .. } => TargetFinish::NotStaged,
        }
    }
}

/// The observable outcome of executing one Routed Asset.
///
/// It embeds the attempt's [`AttemptOutcome`], which owns the mutation state,
/// the Operation Failure (category plus presentable message) and the
/// safe-to-continue verdict; partial or unknown mutation is always unsafe,
/// whatever the producer claimed. The Asset-only failure context (operation,
/// affected path, service detail and attempt-local cleanup failures) stays on
/// the result itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetExecutionResult {
    outcome: AttemptOutcome<AssetExecutionFailure>,
    path: PathBuf,
    operation: String,
    service_detail: String,
    cleanup_failures: Vec<RunFailure>,
}

impl AssetExecutionResult {
    /// A completed attempt that left exactly `mutation`: no mutation or a
    /// Committed Mutation, never partial or unknown.
    pub fn success(mutation: CompletedMutation) -> Self {
        Self {
            outcome: AttemptOutcome::success(mutation),
            path: PathBuf::new(),
            operation: String::new(),
            service_detail: String::new(),
            cleanup_failures: Vec::new(),
        }
    }

    /// A failed attempt with no mutation, safe to continue, at the generic
    /// `execute_asset` boundary. Refine it with the `with_*` builders.
    pub fn failed(failure: AssetExecutionFailure, message: impl Into<String>) -> Self {
        Self {
            outcome: AttemptOutcome::failed(
                OperationFailure::new(failure, message),
                MutationState::None,
                true,
            ),
            path: PathBuf::new(),
            operation: "execute_asset".to_owned(),
            service_detail: String::new(),
            cleanup_failures: Vec::new(),
        }
    }

    /// Sets the durable mutation known at the failed boundary.
    ///
    /// Failure-only: on a successful result this trips a debug assertion and
    /// is otherwise ignored, because a success cannot carry partial or
    /// unknown mutation.
    pub fn with_mutation(mut self, mutation: MutationState) -> Self {
        match &mut self.outcome {
            AttemptOutcome::Failed { mutation: held, .. } => *held = mutation,
            AttemptOutcome::Succeeded { .. } => {
                debug_assert!(false, "failure-only builder `with_mutation` on a success");
            }
        }
        self
    }

    /// Sets the producer's continuation claim; partial or unknown mutation
    /// still makes the verdict `false`.
    ///
    /// Failure-only: on a successful result this trips a debug assertion and
    /// is otherwise ignored, because a success is always safe to continue.
    pub fn with_safe_to_continue(mut self, safe_to_continue: bool) -> Self {
        match &mut self.outcome {
            AttemptOutcome::Failed {
                claimed_safe_to_continue,
                ..
            } => *claimed_safe_to_continue = safe_to_continue,
            AttemptOutcome::Succeeded { .. } => {
                debug_assert!(
                    false,
                    "failure-only builder `with_safe_to_continue` on a success"
                );
            }
        }
        self
    }

    /// Sets the failing boundary's affected source or destination path.
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = path.into();
        self
    }

    /// Sets the stable operation name, such as `load_texture`.
    pub fn with_operation(mut self, operation: impl Into<String>) -> Self {
        self.operation = operation.into();
        self
    }

    /// Sets backend-specific detail, kept apart from the presentable message.
    pub fn with_service_detail(mut self, detail: impl Into<String>) -> Self {
        self.service_detail = detail.into();
        self
    }

    /// The attempt's Attempt Outcome: its mutation state, its Operation
    /// Failure if it failed, and the safe-to-continue verdict.
    pub fn outcome(&self) -> &AttemptOutcome<AssetExecutionFailure> {
        &self.outcome
    }

    /// Reports whether every carried operation completed.
    pub fn succeeded(&self) -> bool {
        self.outcome.succeeded()
    }

    /// The stable failure category, or `None` after success.
    pub fn failure(&self) -> Option<AssetExecutionFailure> {
        self.outcome.failure_category()
    }

    /// The presentable diagnostic, which is the Operation Failure's detail;
    /// empty after success.
    pub fn message(&self) -> &str {
        self.outcome.failure().map_or("", OperationFailure::detail)
    }

    /// Backend-specific detail, kept apart from the message.
    pub fn service_detail(&self) -> &str {
        &self.service_detail
    }

    /// The exact durable mutation known at the failed or completed boundary.
    pub fn mutation_state(&self) -> MutationState {
        self.outcome.mutation()
    }

    /// Whether the run may continue: the Attempt Outcome's verdict, so partial
    /// or unknown mutation is never safe.
    pub fn safe_to_continue(&self) -> bool {
        self.outcome.safe_to_continue()
    }

    /// The failing boundary's affected path.
    pub fn affected_path(&self) -> &Path {
        &self.path
    }

    /// The stable operation name, apart from backend detail.
    pub fn operation(&self) -> &str {
        &self.operation
    }

    /// Safety Cleanup for cleanup failures, Processing Assets for everything else.
    pub fn phase(&self) -> RunPhase {
        if self.failure() == Some(AssetExecutionFailure::CleanupFailed) {
            RunPhase::SafetyCleanup
        } else {
            RunPhase::ProcessingAssets
        }
    }

    /// The stable category of a failed attempt, or `None` after success.
    pub fn failure_category(&self) -> Option<ExecutionFailureCategory> {
        use AssetExecutionFailure::*;
        self.failure().map(|failure| match failure {
            IdentityMismatch | BackendException => ExecutionFailureCategory::Contract,
            ReadFailed | SaveFailed | SourceRemovalFailed | StagingFailed | Ineligible
            | CommitFailed | CleanupFailed => ExecutionFailureCategory::Filesystem,
            LoadFailed | OperationFailed => ExecutionFailureCategory::Backend,
        })
    }

    /// Attempt-local cleanup failures, kept apart from the primary failure.
    pub fn cleanup_failures(&self) -> &[RunFailure] {
        &self.cleanup_failures
    }
}

/// The stateless per-Asset adapter one Asset Executor drives: one trait over
/// all optimizers.
///
/// Each method loads, evaluates or optimizes, and (when changes exist in
/// Apply) stages and writes one Asset without holding a loaded Asset across
/// calls. Durable files change only when the backend writes through
/// [`ExecutionTarget::write_staged`] (or to a path returned by
/// [`ExecutionTarget::stage`]) and the executor publishes that staged file.
///
/// Every call reports its own failure with its detail, which becomes the
/// attempt's service detail. A failure a backend can describe, a native
/// library exception included, is reported that way. A panic is for bugs: it
/// is contained by the run and becomes an Operation Failure with unknown
/// mutation that stops the run.
pub trait AssetExecutionBackend {
    /// Loads and optimizes one Texture according to its Variant and requested
    /// operations. When changes need persisting in Apply, encodes the output
    /// and writes it through [`ExecutionTarget::write_staged`].
    fn optimize_texture(
        &mut self,
        path: &Path,
        variant: TextureVariant,
        operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError>;

    /// Loads one Mesh according to its Variant, runs its requested operations
    /// (optimization and/or Mesh Reference Maintenance), and when changes need
    /// persisting in Apply, serializes the Mesh and writes it through
    /// [`ExecutionTarget::write_staged`].
    ///
    /// `mod_root` is the canonical Mod Root the attempt is attributed to, or
    /// empty for a standalone call without one.
    fn optimize_mesh(
        &mut self,
        path: &Path,
        variant: MeshVariant,
        operations: AssetOperations,
        mod_root: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError>;

    /// Evaluates whether the Animation at `path` needs optimization and, only
    /// when it would change, calls `target.stage()?` and writes the converted
    /// output to the returned staged path in Apply.
    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError>;

    /// Notes that the attempt at `asset` finished with the executor's own
    /// `result`, before any Quarantine changes it and before the next Asset
    /// executes. Does nothing by default.
    ///
    /// A backend whose later attempts depend on earlier outcomes, such as one
    /// withholding Mesh reference rewrites to a Texture whose conversion
    /// failed, records them here.
    fn attempt_finished(&mut self, _asset: &RoutedAsset, _result: &AssetExecutionResult) {}
}

/// The result of a capture before anything is staged: pinning a converted
/// Texture's source, or capturing a destination.
///
/// Nothing has been staged or changed, and the next Asset does not depend on
/// this one, so it is safe to continue whatever the error. A link or a
/// hard-linked file is [`AssetExecutionFailure::Ineligible`]; any other error,
/// such as a sharing violation or a changed parent, is `StagingFailed`.
/// Dry Run reports the same `Ineligible` result through
/// [`probe_ineligibility`], so it predicts what Apply would refuse.
fn capture_failed(
    kind: &str,
    boundary: &str,
    path: &Path,
    error: &StagingError,
) -> AssetExecutionResult {
    let (category, message) = match error {
        StagingError::Ineligible { .. } => (
            AssetExecutionFailure::Ineligible,
            format!("{kind} is a link or a hard-linked file, which CAO does not replace."),
        ),
        _ => (
            AssetExecutionFailure::StagingFailed,
            format!("Failed to prepare {kind} staging."),
        ),
    };
    AssetExecutionResult::failed(category, message)
        .with_path(path)
        .with_operation(boundary)
        .with_service_detail(error.to_string())
}

/// Abandons a staged file the attempt will not publish, so its sibling and
/// manifest record do not outlive the attempt. A failure only logs: what
/// remains stays owned, for Safety Cleanup, and the attempt's own result is
/// what the run needs.
fn abandon(receipt: PublicationReceipt, staged: &Path) {
    if let Err(error) = receipt.abandon() {
        log::warn!("{} is left for Safety Cleanup: {error}", staged.display());
    }
}

/// The `StagingFailed` result of a producer whose staging boundary failed,
/// from staging onward.
///
/// Only a [`StagingError::is_lookup`] failure is safe to continue: it comes
/// before the ownership manifest changes. Any other may leave the run's
/// Temporary Ownership scope where the next staging operation would fail the
/// same way, so it stops the run.
fn staging_failed(
    kind: &str,
    boundary: &str,
    path: &Path,
    mutation: MutationState,
    error: &StagingError,
) -> AssetExecutionResult {
    AssetExecutionResult::failed(
        AssetExecutionFailure::StagingFailed,
        format!("Failed to prepare {kind} staging."),
    )
    .with_mutation(mutation)
    .with_safe_to_continue(error.is_lookup())
    .with_path(path)
    .with_operation(boundary)
    .with_service_detail(error.to_string())
}

/// The result of a load the backend refused, with the backend's detail.
///
/// Content the backend cannot decode is `LoadFailed`, which Apply
/// quarantines; a file it could not read is `ReadFailed`, which it does not.
/// Both leave nothing changed and are safe to continue: the next Asset does
/// not depend on this one.
fn load_failed(
    kind: &str,
    operation: &str,
    path: &Path,
    failure: LoadFailure,
) -> AssetExecutionResult {
    let (category, message) = match &failure {
        LoadFailure::Undecodable(_) => (
            AssetExecutionFailure::LoadFailed,
            format!("Failed to load {kind}."),
        ),
        LoadFailure::Unreadable(_) => (
            AssetExecutionFailure::ReadFailed,
            format!("Failed to read {kind}."),
        ),
    };
    AssetExecutionResult::failed(category, message)
        .with_path(path)
        .with_operation(operation)
        .with_service_detail(failure.detail())
}

/// The `CommitFailed` result of a publication that did not release its
/// temporary name, or `None` when it completed. The mutation and the
/// continuation verdict are the receipt's.
fn publication_failure(
    publication: &PublicationResult,
    message: &str,
    path: &Path,
    boundary: &str,
) -> Option<AssetExecutionResult> {
    if publication.state == PublicationState::PublishedAndReleased {
        return None;
    }
    Some(
        AssetExecutionResult::failed(AssetExecutionFailure::CommitFailed, message)
            .with_mutation(publication.mutation())
            .with_safe_to_continue(publication.safe_to_continue())
            .with_path(path)
            .with_operation(boundary)
            .with_service_detail(publication.error_detail.clone()),
    )
}

/// The completed, mutation-free result of a Texture conversion whose DDS
/// destination is already occupied, logged so the user learns why the source
/// is still there.
///
/// The DDS already in place is the file the game loads; the convertible source
/// beside it is whatever its author left behind. Converting would replace the
/// first with a re-encode of the second and then delete the second, and
/// nothing could undo that. So neither file is touched.
///
/// This is a success, not an Operation Failure: nothing went wrong, and a
/// backend that withholds Mesh reference rewrites after a failed conversion
/// must not withhold this one, because the DDS the reference would name
/// exists.
fn conversion_withheld(source: &Path, output: &Path) -> AssetExecutionResult {
    log::warn!(
        "{} was not converted: {} already exists and was kept.",
        source.display(),
        output.display()
    );
    AssetExecutionResult::success(CompletedMutation::None)
}

/// Whether a file stands at `path`, read without following a link.
///
/// Dry Run's stand-in for [`PublicationTarget::is_occupied`]: it captures
/// nothing, yet must report the same decision Apply would make. A directory
/// does not count, as in the capture.
///
/// [`PublicationTarget::is_occupied`]: crate::run::PublicationTarget::is_occupied
fn file_stands_at(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_dir())
}

/// The absolute form of an execution path; discovery already yields absolute
/// paths, so this only guards a relative one from a test or adapter.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The Mod Root a publication is confined to: the attributed root, or the
/// Asset's own folder for a standalone call without one.
fn publication_root(mod_root: &Path, destination: &Path) -> PathBuf {
    if mod_root.as_os_str().is_empty() {
        destination.parent().unwrap_or(destination).to_path_buf()
    } else {
        absolute(mod_root)
    }
}

/// Whether a backend's output at `path` is a non-empty regular file, read
/// from its metadata alone, without following a link.
///
/// That is all a staged output must be before it is published: the
/// publication flushes it through an exclusive open, and only a converted
/// Texture's output, which must still hold its bytes when its source is
/// deleted, is hashed (audit CORE-4).
fn usable_output(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() != 0)
}

/// Whether the staged output at `staged` holds exactly the bytes of the file
/// at `destination` it would replace, compared byte for byte.
///
/// Publishing such an output would rewrite the file with what it already
/// holds and report a Committed Mutation, so a run over an already optimized
/// tree would never be idempotent: a Mesh re-saved at the medium level, or
/// one whose Resave option is on, reaches here on every run. Different sizes
/// are told apart from metadata alone. Any error reads as "not identical",
/// so the output is published as it would have been.
fn identical_output(staged: &Path, destination: &Path) -> bool {
    let size = |path: &Path| {
        std::fs::symlink_metadata(path)
            .ok()
            .map(|metadata| metadata.len())
    };
    match (size(staged), size(destination)) {
        (Some(left), Some(right)) if left == right => {}
        _ => return false,
    }
    let (Ok(left), Ok(right)) = (File::open(staged), File::open(destination)) else {
        return false;
    };
    same_contents(left, right).unwrap_or(false)
}

/// Whether `left` and `right` yield the same bytes to their ends.
fn same_contents(left: impl Read, right: impl Read) -> std::io::Result<bool> {
    let mut left = std::io::BufReader::with_capacity(65536, left);
    let mut right = std::io::BufReader::with_capacity(65536, right);
    loop {
        let (left_bytes, right_bytes) = (left.fill_buf()?, right.fill_buf()?);
        if left_bytes.is_empty() || right_bytes.is_empty() {
            return Ok(left_bytes.is_empty() && right_bytes.is_empty());
        }
        let count = left_bytes.len().min(right_bytes.len());
        if left_bytes[..count] != right_bytes[..count] {
            return Ok(false);
        }
        left.consume(count);
        right.consume(count);
    }
}

/// The size and FNV-1a hash of a readable, non-empty regular file, without
/// following a link. `None` when it is anything else.
fn asset_fingerprint(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let (size, hash) = fingerprint(&mut file).ok()?;
    (size != 0).then_some((size, hash))
}

/// A converted Texture's source, pinned before loading so that only that
/// file object can be deleted once its replacement is published.
///
/// Write sharing is denied, so the loaded bytes cannot change underneath it;
/// delete sharing is granted, so readers, renames and the later delete-access
/// open still work. Because the pin itself keeps the bytes from changing, it
/// checks only that its path still names the pinned file object, and never
/// hashes the source (audit CORE-4). The one open a deny-write share mode
/// does not refuse, an elevated process's backup-semantics open (see
/// [`Open::directory`]), is no more a concern here than for every other pin
/// CAO holds.
struct PinnedSource {
    path: PathBuf,
    file: Option<File>,
    identity: FileIdentity,
}

impl PinnedSource {
    /// Pins an ordinary, single-link, non-empty source. A link or a
    /// hard-linked source is [`StagingError::Ineligible`].
    fn open(path: &Path) -> Result<Self, StagingError> {
        let io = |context: &'static str| StagingError::io(context, path);
        let file = Open::new(
            Access::READ_DATA | Access::READ_ATTRIBUTES,
            Share::READ | Share::DELETE,
        )
        .open(path)
        .map_err(io("Pin Texture source"))?;
        let facts = FileFacts::of(&file).map_err(io("Inspect"))?;
        if let Some(ineligible) = ineligibility(path, &facts) {
            return Err(ineligible);
        }
        let identity = FileIdentity::of(&file).map_err(io("Identify"))?;
        if facts.is_ordinary_file() && facts.link_count() == 1 && facts.size() != 0 {
            Ok(Self {
                path: path.to_path_buf(),
                file: Some(file),
                identity,
            })
        } else {
            Err(StagingError::Invalid(
                "Convertible Texture source is not an ordinary readable file.".to_owned(),
            ))
        }
    }

    /// The identity of the ordinary single-link file `path` names now.
    fn open_identity(
        path: &Path,
        access: Access,
        share: Share,
    ) -> Result<(File, FileIdentity), String> {
        let file = Open::new(access, share)
            .open(path)
            .map_err(|error| format!("Cannot open {}: {error}", path.display()))?;
        let facts = FileFacts::of(&file)
            .map_err(|error| format!("Cannot inspect {}: {error}", path.display()))?;
        if !facts.is_ordinary_file() || facts.link_count() != 1 {
            return Err(format!(
                "{} is no longer an ordinary single-link file.",
                path.display()
            ));
        }
        let identity = FileIdentity::of(&file)
            .map_err(|error| format!("Cannot identify {}: {error}", path.display()))?;
        Ok((file, identity))
    }

    /// Whether the original path still names the pinned file, which the pin
    /// has kept from being written since it was opened.
    fn unchanged_at_path(&self) -> bool {
        if self.file.is_none() {
            return false;
        }
        Self::open_identity(
            &self.path,
            Access::READ_ATTRIBUTES,
            Share::READ | Share::WRITE | Share::DELETE,
        )
        .is_ok_and(|(_, identity)| identity == self.identity)
    }

    /// Deletes the pinned file object, never whatever replaced it at its
    /// path, and releases the pin.
    ///
    /// # Errors
    /// A concrete diagnostic describing why the pinned source could not be
    /// verified or deleted.
    fn remove_verified(&mut self) -> Result<(), String> {
        if !self.unchanged_at_path() {
            return Err(format!(
                "Converted Texture source {} changed or is no longer accessible before removal.",
                self.path.display()
            ));
        }
        let (deletion, identity) = Self::open_identity(
            &self.path,
            Access::DELETE | Access::READ_ATTRIBUTES,
            Share::READ | Share::DELETE,
        )?;
        if identity != self.identity || !self.unchanged_at_path() {
            return Err(format!(
                "Converted Texture source {} changed before deletion.",
                self.path.display()
            ));
        }
        delete_by_handle(&deletion)
            .map_err(|error| format!("Cannot delete {}: {error}", self.path.display()))?;
        // Closing both handles lets the disposition take effect.
        drop(deletion);
        self.file = None;
        Ok(())
    }
}

struct AssetErrorContext<'a> {
    kind: &'static str,
    load_operation: &'static str,
    optimize_operation: &'static str,
    save_operation: &'static str,
    source_path: &'a Path,
    save_path: &'a Path,
}

fn save_failed(kind: &str, operation: &str, path: &Path, detail: String) -> AssetExecutionResult {
    AssetExecutionResult::failed(
        AssetExecutionFailure::SaveFailed,
        format!("Failed to save {kind}."),
    )
    .with_path(path)
    .with_operation(operation)
    .with_service_detail(detail)
}

/// Maps an [`AssetBackendError`] returned by the backend into an
/// [`AssetExecutionResult`], abandoning any staged receipt on failure.
fn finish_backend_error(
    mut target: ExecutionTarget<'_>,
    error: AssetBackendError,
    context: AssetErrorContext<'_>,
) -> AssetExecutionResult {
    if matches!(error, AssetBackendError::StagingAborted) {
        return match target.finish() {
            TargetFinish::Aborted(result) => result,
            TargetFinish::Staged(receipt, staged)
            | TargetFinish::WriteFailed(receipt, staged, _) => {
                abandon(receipt, &staged);
                AssetExecutionResult::failed(
                    AssetExecutionFailure::BackendException,
                    "Backend aborted staging without a staging failure.",
                )
                .with_mutation(MutationState::PartialOrUnknown)
                .with_safe_to_continue(false)
                .with_path(context.source_path)
            }
            TargetFinish::NotStaged => AssetExecutionResult::failed(
                AssetExecutionFailure::BackendException,
                "Backend aborted staging without a staging failure.",
            )
            .with_mutation(MutationState::PartialOrUnknown)
            .with_safe_to_continue(false)
            .with_path(context.source_path),
        };
    }

    target.abandon_if_staged();
    match error {
        AssetBackendError::Load(failure) => load_failed(
            context.kind,
            context.load_operation,
            context.source_path,
            failure,
        ),
        AssetBackendError::Evaluation(detail) => AssetExecutionResult::failed(
            AssetExecutionFailure::OperationFailed,
            format!("Failed to optimize {}.", context.kind),
        )
        .with_path(context.source_path)
        .with_operation("evaluate_animation")
        .with_service_detail(detail),
        AssetBackendError::Operation(detail) => AssetExecutionResult::failed(
            AssetExecutionFailure::OperationFailed,
            format!("Failed to optimize {}.", context.kind),
        )
        .with_path(context.source_path)
        .with_operation(context.optimize_operation)
        .with_service_detail(detail),
        AssetBackendError::ReferenceMaintenance(detail) => AssetExecutionResult::failed(
            AssetExecutionFailure::OperationFailed,
            "Failed to maintain Mesh references.",
        )
        .with_path(context.source_path)
        .with_operation("maintain_mesh_references")
        .with_service_detail(detail),
        AssetBackendError::Save(detail) => save_failed(
            context.kind,
            context.save_operation,
            context.save_path,
            detail,
        ),
        AssetBackendError::StagingAborted => unreachable!("handled above"),
    }
}

/// Verifies the published DDS output and removes the pinned convertible
/// Texture source, classifying any failure by whether both files remain
/// intact and unchanged.
fn remove_converted_source(
    path: &Path,
    output: &Path,
    output_before: Option<(u64, u64)>,
    source_pin: &mut Option<PinnedSource>,
    mutation: MutationState,
    remove: impl FnOnce(&mut Option<PinnedSource>) -> Result<(), String>,
) -> AssetExecutionResult {
    let output_intact = || asset_fingerprint(output) == output_before;
    let source_intact =
        |pin: &Option<PinnedSource>| pin.as_ref().is_some_and(PinnedSource::unchanged_at_path);
    let removal_failed = |message: &str, mutation, safe| {
        AssetExecutionResult::failed(AssetExecutionFailure::SourceRemovalFailed, message)
            .with_mutation(mutation)
            .with_safe_to_continue(safe)
            .with_path(path)
            .with_operation("remove_texture_source")
    };
    if !output_intact() {
        return removal_failed(
            "Cannot verify conversion files before removal.",
            MutationState::PartialOrUnknown,
            false,
        );
    }
    if !source_intact(source_pin) {
        return removal_failed(
            "Cannot verify conversion files before removal.",
            mutation,
            false,
        );
    }
    if let Err(detail) = remove(source_pin) {
        let usable = output_intact() && source_intact(source_pin);
        let mutation = if usable {
            mutation
        } else {
            MutationState::PartialOrUnknown
        };
        return removal_failed(
            "Failed to remove converted Texture source.",
            mutation,
            usable,
        )
        .with_service_detail(detail);
    }
    AssetExecutionResult::success(CompletedMutation::Committed)
}

/// Executes carried Routed Asset facts through one backend, without reclassification.
pub(crate) struct AssetExecutor<'b> {
    backend: &'b mut dyn AssetExecutionBackend,
}

impl<'b> AssetExecutor<'b> {
    /// Borrows the backend for every attempt this executor makes.
    pub(crate) fn new(backend: &'b mut dyn AssetExecutionBackend) -> Self {
        Self { backend }
    }

    /// Executes one attempt under the run's Temporary Ownership.
    ///
    /// `mod_root` is the canonical Mod Root the attempt is attributed to; the
    /// run freezes it before any source can change, and every publication is
    /// confined to it. Only Apply stages anything in `artifacts`.
    pub(crate) fn execute(
        &mut self,
        asset: &RoutedAsset,
        artifacts: &mut TemporaryArtifactRegistry,
        mod_root: &Path,
    ) -> AssetExecutionResult {
        match asset.target() {
            OptimizerTarget::Texture => self.execute_texture(asset, artifacts, mod_root),
            OptimizerTarget::Mesh => self.execute_mesh(asset, artifacts, mod_root),
            OptimizerTarget::Animation => self.execute_animation(asset, artifacts, mod_root),
            OptimizerTarget::Archive => {
                unreachable!("Archive targets are owned by Archive phases, never AssetExecutor")
            }
        }
    }

    /// Optimizes one Texture and, in Apply, publishes its staged output. A
    /// conversion also removes its verified source afterwards.
    fn execute_texture(
        &mut self,
        asset: &RoutedAsset,
        artifacts: &mut TemporaryArtifactRegistry,
        mod_root: &Path,
    ) -> AssetExecutionResult {
        let path = asset.execution_path();
        let AssetIdentity::Texture(variant) = asset.identity() else {
            return AssetExecutionResult::failed(
                AssetExecutionFailure::IdentityMismatch,
                "Texture target does not carry a Texture identity.",
            )
            .with_safe_to_continue(false)
            .with_path(path);
        };
        let apply = asset.execution_mode() == ExecutionMode::Apply;
        let converting = variant == TextureVariant::Convertible
            && asset.operations().contains(AssetOperation::Conversion);
        // A Convertible Texture's output is a different file from its source,
        // so publishing it could replace a file this attempt never read.
        let separate_output = variant == TextureVariant::Convertible;
        let output = absolute(&if separate_output {
            path.with_extension("dds")
        } else {
            path.to_path_buf()
        });

        // A removal may fail after changing either path, so the source's
        // opened identity and the saved output's bytes are both pinned down
        // before anything is published.
        let mut source_pin = None;
        let mut target = if apply {
            if converting {
                match PinnedSource::open(path) {
                    Ok(pin) => source_pin = Some(pin),
                    Err(error) => {
                        return capture_failed("Texture", "pin_texture_source", path, &error);
                    }
                }
            }
            let root = publication_root(mod_root, &output);
            match artifacts.capture_publication_target(&root, &output) {
                // Before the backend loads anything: the source pin, if one
                // was taken, is dropped on the way out.
                Ok(captured) if separate_output && captured.is_occupied() => {
                    return conversion_withheld(path, &output);
                }
                Ok(captured) => ExecutionTarget::apply_captured(
                    artifacts,
                    captured,
                    "Texture",
                    "stage_texture",
                    output.clone(),
                ),
                Err(error) => {
                    return capture_failed("Texture", "capture_texture_destination", path, &error);
                }
            }
        } else {
            // Dry Run reports what Apply would do, in the order Apply's pin
            // and capture would find it.
            if converting && let Some(error) = probe_ineligibility(path) {
                return capture_failed("Texture", "pin_texture_source", path, &error);
            }
            if let Some(error) = probe_ineligibility(&output) {
                return capture_failed("Texture", "capture_texture_destination", path, &error);
            }
            if separate_output && file_stands_at(&output) {
                return conversion_withheld(path, &output);
            }
            ExecutionTarget::dry_run()
        };

        if let Err(error) =
            self.backend
                .optimize_texture(path, variant, asset.operations(), &mut target)
        {
            return finish_backend_error(
                target,
                error,
                AssetErrorContext {
                    kind: "Texture",
                    load_operation: "load_texture",
                    optimize_operation: "optimize_texture",
                    save_operation: "save_texture",
                    source_path: path,
                    save_path: &output,
                },
            );
        }

        let (receipt, staged) = match target.finish() {
            TargetFinish::Staged(receipt, staged) => (receipt, staged),
            TargetFinish::WriteFailed(receipt, staged, detail) => {
                abandon(receipt, &staged);
                return save_failed("Texture", "save_texture", &output, detail);
            }
            TargetFinish::NotStaged => {
                return AssetExecutionResult::success(CompletedMutation::None);
            }
            TargetFinish::Aborted(result) => return result,
        };

        // Only a conversion compares the published output's bytes again
        // before deleting its source, so only a conversion hashes them; any
        // other output needs only to exist.
        let output_before = if converting {
            asset_fingerprint(&staged)
        } else {
            None
        };
        if !usable_output(&staged) || (converting && output_before.is_none()) {
            abandon(receipt, &staged);
            return AssetExecutionResult::failed(
                AssetExecutionFailure::SaveFailed,
                "Saved Texture is not a usable regular file.",
            )
            .with_path(&output)
            .with_operation("save_texture");
        }
        // A separate output's destination was free when it was captured, so
        // only an in-place output can repeat what is already there.
        if !separate_output && identical_output(&staged, &output) {
            abandon(receipt, &staged);
            return AssetExecutionResult::success(CompletedMutation::None);
        }

        // A separate output was free when it was captured, and `NoReplace` has
        // the rename itself refuse a file that appeared there since; an
        // in-place output replaces the original it was made from.
        let policy = if separate_output {
            PublicationPolicy::NoReplace
        } else {
            PublicationPolicy::Replace
        };
        // Publication commits the destination before releasing ownership, and
        // its result carries that fact even when the release fails.
        let publication = receipt.publish(&output, policy);
        let mutation = publication.mutation();
        if let Some(failure) = publication_failure(
            &publication,
            "Failed to publish Texture output.",
            &output,
            "commit_texture",
        ) {
            return failure;
        }
        // Past `publication_failure` the publication was released, so the
        // output is a Committed Mutation; `mutation` is that same fact, kept
        // as a three-state value for the source-removal failures below.
        if !converting {
            return AssetExecutionResult::success(CompletedMutation::Committed);
        }

        remove_converted_source(
            path,
            &output,
            output_before,
            &mut source_pin,
            mutation,
            |pin| {
                pin.as_mut()
                    .ok_or_else(|| "Converted Texture source was not pinned.".to_owned())?
                    .remove_verified()
            },
        )
    }

    /// Optimizes a Mesh and, in Apply, publishes its staged output once.
    fn execute_mesh(
        &mut self,
        asset: &RoutedAsset,
        artifacts: &mut TemporaryArtifactRegistry,
        mod_root: &Path,
    ) -> AssetExecutionResult {
        let path = asset.execution_path();
        let AssetIdentity::Mesh(variant) = asset.identity() else {
            return AssetExecutionResult::failed(
                AssetExecutionFailure::IdentityMismatch,
                "Mesh target does not carry a Mesh identity.",
            )
            .with_safe_to_continue(false)
            .with_path(path);
        };
        let destination = absolute(path);
        let mut target = if asset.execution_mode() == ExecutionMode::Apply {
            let root = publication_root(mod_root, &destination);
            match artifacts.capture_publication_target(&root, &destination) {
                Ok(captured) => ExecutionTarget::apply_captured(
                    artifacts,
                    captured,
                    "Mesh",
                    "stage_mesh",
                    path.to_path_buf(),
                ),
                Err(error) => {
                    return capture_failed("Mesh", "capture_mesh_destination", path, &error);
                }
            }
        } else {
            if let Some(error) = probe_ineligibility(&destination) {
                // Dry Run reports what Apply's capture would refuse.
                return capture_failed("Mesh", "capture_mesh_destination", path, &error);
            }
            ExecutionTarget::dry_run()
        };

        if let Err(error) =
            self.backend
                .optimize_mesh(path, variant, asset.operations(), mod_root, &mut target)
        {
            return finish_backend_error(
                target,
                error,
                AssetErrorContext {
                    kind: "Mesh",
                    load_operation: "load_mesh",
                    optimize_operation: "optimize_mesh",
                    save_operation: "save_mesh",
                    source_path: path,
                    save_path: path,
                },
            );
        }

        let (receipt, staged) = match target.finish() {
            TargetFinish::Staged(receipt, staged) => (receipt, staged),
            TargetFinish::WriteFailed(receipt, staged, detail) => {
                abandon(receipt, &staged);
                return save_failed("Mesh", "save_mesh", path, detail);
            }
            TargetFinish::NotStaged => {
                return AssetExecutionResult::success(CompletedMutation::None);
            }
            TargetFinish::Aborted(result) => return result,
        };

        if !usable_output(&staged) {
            abandon(receipt, &staged);
            return AssetExecutionResult::failed(
                AssetExecutionFailure::SaveFailed,
                "Saved Mesh is not a usable regular file.",
            )
            .with_path(path)
            .with_operation("save_mesh");
        }
        // A re-save that reproduces the Mesh is no change (audit BE-6).
        if identical_output(&staged, &destination) {
            abandon(receipt, &staged);
            return AssetExecutionResult::success(CompletedMutation::None);
        }
        // Publication commits the replacement before releasing Temporary
        // Ownership; that fact is kept when the release fails.
        let publication = receipt.publish(&destination, PublicationPolicy::Replace);
        if let Some(failure) = publication_failure(
            &publication,
            "Failed to publish Mesh output.",
            path,
            "commit_mesh",
        ) {
            return failure;
        }
        // Past `publication_failure` the publication was released: a Committed
        // Mutation.
        AssetExecutionResult::success(CompletedMutation::Committed)
    }

    /// Optimizes an Animation, deferring destination capture and staging until
    /// the backend confirms the Animation needs work.
    fn execute_animation(
        &mut self,
        asset: &RoutedAsset,
        artifacts: &mut TemporaryArtifactRegistry,
        mod_root: &Path,
    ) -> AssetExecutionResult {
        let path = asset.execution_path();
        if asset.identity() != AssetIdentity::Animation {
            return AssetExecutionResult::failed(
                AssetExecutionFailure::IdentityMismatch,
                "Animation target does not carry an Animation identity.",
            )
            .with_safe_to_continue(false)
            .with_path(path)
            .with_operation("execute_animation");
        }
        if !asset.operations().contains(AssetOperation::Optimization) {
            return AssetExecutionResult::failed(
                AssetExecutionFailure::OperationFailed,
                "Animation does not carry optimization work.",
            )
            .with_safe_to_continue(false)
            .with_path(path)
            .with_operation("execute_animation");
        }

        let destination = absolute(path);
        // Capture (and Dry Run's ineligibility probe) is deferred into
        // `target.stage()`, so an Animation that needs no work is never
        // snapshotted or staged (audit BE-7).
        let mut target = if asset.execution_mode() == ExecutionMode::Apply {
            let root = publication_root(mod_root, &destination);
            ExecutionTarget::apply_deferred_animation(artifacts, root, destination.clone(), path)
        } else {
            ExecutionTarget::dry_run_animation(path, destination.clone())
        };

        if let Err(error) = self.backend.optimize_animation(path, &mut target) {
            return finish_backend_error(
                target,
                error,
                AssetErrorContext {
                    kind: "Animation",
                    load_operation: "load_animation",
                    optimize_operation: "optimize_animation",
                    save_operation: "save_animation",
                    source_path: path,
                    save_path: path,
                },
            );
        }

        let (receipt, staged) = match target.finish() {
            TargetFinish::Staged(receipt, staged) => (receipt, staged),
            TargetFinish::WriteFailed(receipt, staged, detail) => {
                abandon(receipt, &staged);
                return save_failed("Animation", "save_animation", path, detail);
            }
            TargetFinish::NotStaged => {
                return AssetExecutionResult::success(CompletedMutation::None);
            }
            TargetFinish::Aborted(result) => return result,
        };

        if !usable_output(&staged) {
            abandon(receipt, &staged);
            return AssetExecutionResult::failed(
                AssetExecutionFailure::SaveFailed,
                "Animation output is not a usable regular file.",
            )
            .with_path(path)
            .with_operation("save_animation");
        }
        // A conversion that reproduces its source is no change.
        if identical_output(&staged, &destination) {
            abandon(receipt, &staged);
            return AssetExecutionResult::success(CompletedMutation::None);
        }
        // The native replacement precedes the ownership release; a release
        // failure still leaves a Committed Mutation, unsafe to continue.
        let publication = receipt.publish(&destination, PublicationPolicy::Replace);
        if let Some(failure) = publication_failure(
            &publication,
            "Failed to publish Animation output.",
            path,
            "commit_animation",
        ) {
            return failure;
        }
        // Past `publication_failure` the publication was released: a Committed
        // Mutation.
        AssetExecutionResult::success(CompletedMutation::Committed)
    }
}

/// Finishes one attempt: logs a failure and, in Apply, quarantines a Texture
/// or Mesh whose content the backend could not decode (`LoadFailed`).
///
/// A `ReadFailed` Asset is left alone: the backend could not read it at all,
/// because another program holds it, access is denied, or decoding ran out of
/// memory, so nothing says the file is corrupt. Renaming it would hide a
/// sound file from the game for a passing condition. It stays packable, which
/// is right for a sound file, so the attempt stays safe to continue.
///
/// Quarantine renames the Asset to `<name>.caobad` (or `.caobad.1`, `.2`, …)
/// with a no-replace rename, so a later run and Archive creation leave it
/// alone, and records the rename as a Committed Mutation. An Asset that
/// cannot be renamed is still packable, so the run must not continue to
/// Archive Finalization: the attempt becomes unsafe. Dry Run only reports the
/// failure.
///
/// A Mesh is quarantined whichever operation routed it, so Texture conversion,
/// which routes every Mesh for Mesh Reference Maintenance, quarantines a Mesh
/// the backend cannot load.
pub(crate) fn quarantine_failed_load(
    asset: &RoutedAsset,
    result: AssetExecutionResult,
) -> AssetExecutionResult {
    if result.succeeded() {
        return result;
    }
    let path = asset.execution_path();
    log::error!(
        "Cannot process Routed Asset: {}\n{}",
        path.display(),
        result.message()
    );
    if !result.service_detail().is_empty() {
        log::error!("{}", result.service_detail());
    }
    // Only Textures and Meshes are loaded before they are processed; an
    // Animation never fails with LoadFailed.
    if asset.execution_mode() != ExecutionMode::Apply
        || !matches!(
            asset.target(),
            OptimizerTarget::Texture | OptimizerTarget::Mesh
        )
        || result.failure() != Some(AssetExecutionFailure::LoadFailed)
    {
        return result;
    }
    match quarantine(path) {
        Some(quarantined) => {
            log::error!(
                "{} was renamed to {}",
                path.display(),
                quarantined.display()
            );
            result.with_mutation(MutationState::Committed)
        }
        None => {
            log::error!("Please remove {}", path.display());
            result.with_safe_to_continue(false)
        }
    }
}

/// Renames `path` to the first free `.caobad` name, returning it.
///
/// Each candidate is tried with a no-replace rename of the opened file, so an
/// entry that appears at the candidate is never overwritten and the check
/// cannot race the rename.
fn quarantine(path: &Path) -> Option<PathBuf> {
    const ERROR_FILE_EXISTS: i32 = 80;
    const ERROR_ALREADY_EXISTS: i32 = 183;
    let path = absolute(path);
    let file = Open::new(
        Access::DELETE | Access::READ_ATTRIBUTES,
        Share::READ | Share::WRITE | Share::DELETE,
    )
    .open(&path)
    .inspect_err(|error| log::error!("Cannot open {} to quarantine it: {error}", path.display()))
    .ok()?;
    let mut name = path.clone().into_os_string();
    name.push(".caobad");
    let mut candidate = PathBuf::from(name);
    for suffix in 1u64.. {
        match rename_by_handle(&file, &candidate, RenameMode::NoReplace) {
            Ok(()) => return Some(candidate),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS)
                ) =>
            {
                let mut name = path.clone().into_os_string();
                name.push(format!(".caobad.{suffix}"));
                candidate = PathBuf::from(name);
            }
            Err(error) => {
                log::error!("Cannot quarantine {}: {error}", path.display());
                return None;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::create_run_id;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join("cao-core-unit")
                .join(format!("execution-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(cao_winfs::canonical(&dir).unwrap())
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn converted_texture_removal_reports_partial_or_unknown_when_output_missing_after_publish() {
        let dir = ScratchDir::new("removal-output-missing");
        let source = dir.path().join("source.tga");
        let output = dir.path().join("source.dds");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&output, b"converted").unwrap();

        let mut source_pin = Some(PinnedSource::open(&source).unwrap());
        let output_before = asset_fingerprint(&output);
        assert!(output_before.is_some());

        std::fs::remove_file(&output).unwrap();

        let mut removal_called = false;
        let result = remove_converted_source(
            &source,
            &output,
            output_before,
            &mut source_pin,
            MutationState::Committed,
            |_| {
                removal_called = true;
                Ok(())
            },
        );

        assert!(
            !removal_called,
            "source must not be removed if output vanished"
        );
        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::SourceRemovalFailed)
        );
        assert_eq!(result.mutation_state(), MutationState::PartialOrUnknown);
        assert!(!result.safe_to_continue());
        assert_eq!(result.operation(), "remove_texture_source");
        assert_eq!(result.affected_path(), source);
        assert_eq!(std::fs::read(&source).unwrap(), b"original");
    }

    #[test]
    fn converted_texture_removal_reports_partial_or_unknown_when_output_changed_after_publish() {
        let dir = ScratchDir::new("removal-output-changed");
        let source = dir.path().join("source.tga");
        let output = dir.path().join("source.dds");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&output, b"converted").unwrap();

        let mut source_pin = Some(PinnedSource::open(&source).unwrap());
        let output_before = asset_fingerprint(&output);
        assert!(output_before.is_some());

        std::fs::write(&output, b"corrupted").unwrap();

        let mut removal_called = false;
        let result = remove_converted_source(
            &source,
            &output,
            output_before,
            &mut source_pin,
            MutationState::Committed,
            |_| {
                removal_called = true;
                Ok(())
            },
        );

        assert!(
            !removal_called,
            "source must not be removed if output changed"
        );
        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::SourceRemovalFailed)
        );
        assert_eq!(result.mutation_state(), MutationState::PartialOrUnknown);
        assert!(!result.safe_to_continue());
        assert_eq!(result.operation(), "remove_texture_source");
        assert_eq!(result.affected_path(), source);
        assert_eq!(std::fs::read(&source).unwrap(), b"original");
    }

    #[test]
    fn converted_texture_removal_stays_committed_and_safe_when_removal_fails_with_both_files_intact()
     {
        let dir = ScratchDir::new("removal-error-intact");
        let source = dir.path().join("source.tga");
        let output = dir.path().join("source.dds");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&output, b"converted").unwrap();

        let mut source_pin = Some(PinnedSource::open(&source).unwrap());
        let output_before = asset_fingerprint(&output);

        // Hold an extra reader without delete sharing so PinnedSource::remove_verified
        // fails with a real OS sharing violation while leaving both files intact.
        let blocker = Open::new(Access::READ_DATA, Share::READ)
            .open(&source)
            .unwrap();

        let result = remove_converted_source(
            &source,
            &output,
            output_before,
            &mut source_pin,
            MutationState::Committed,
            |pin| pin.as_mut().unwrap().remove_verified(),
        );

        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::SourceRemovalFailed)
        );
        assert_eq!(result.mutation_state(), MutationState::Committed);
        assert!(result.safe_to_continue());
        assert_eq!(result.operation(), "remove_texture_source");
        assert_eq!(result.affected_path(), source);
        assert!(
            !result.service_detail().is_empty(),
            "remove_verified must provide concrete error detail"
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"original");
        assert_eq!(std::fs::read(&output).unwrap(), b"converted");

        drop(blocker);
        drop(source_pin);
    }

    #[test]
    fn converted_texture_removal_reports_partial_or_unknown_when_removal_fails_after_damage() {
        let dir = ScratchDir::new("removal-error-damaged");
        let source = dir.path().join("source.tga");
        let output = dir.path().join("source.dds");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&output, b"converted").unwrap();

        let mut source_pin = Some(PinnedSource::open(&source).unwrap());
        let output_before = asset_fingerprint(&output);

        let result = remove_converted_source(
            &source,
            &output,
            output_before,
            &mut source_pin,
            MutationState::Committed,
            |_| {
                std::fs::remove_file(&output).unwrap();
                Err("simulated removal error after output loss".to_owned())
            },
        );

        assert_eq!(
            result.failure(),
            Some(AssetExecutionFailure::SourceRemovalFailed)
        );
        assert_eq!(result.mutation_state(), MutationState::PartialOrUnknown);
        assert!(!result.safe_to_continue());
        assert_eq!(result.operation(), "remove_texture_source");
        assert_eq!(result.affected_path(), source);
        assert_eq!(
            result.service_detail(),
            "simulated removal error after output loss"
        );
    }

    #[test]
    fn execution_target_stage_is_idempotent_in_apply_and_none_in_dry_run() {
        let mut dry = ExecutionTarget::dry_run();
        assert_eq!(dry.mode(), ExecutionMode::DryRun);
        assert_eq!(dry.stage().unwrap(), None);
        assert_eq!(dry.stage().unwrap(), None);

        let dir = ScratchDir::new("target-stage-idempotent");
        let destination = dir.path().join("asset.dds");
        std::fs::write(&destination, b"original").unwrap();
        let mut artifacts = TemporaryArtifactRegistry::new(create_run_id());
        let captured = artifacts
            .capture_publication_target(dir.path(), &destination)
            .unwrap();

        let mut apply = ExecutionTarget::apply_captured(
            &mut artifacts,
            captured,
            "Texture",
            "stage_texture",
            destination.clone(),
        );
        assert_eq!(apply.mode(), ExecutionMode::Apply);
        let first = apply.stage().unwrap().unwrap().to_path_buf();
        let second = apply.stage().unwrap().unwrap().to_path_buf();
        assert_eq!(first, second);
        assert!(first.exists());

        apply.abandon_if_staged();
        assert!(!first.exists());
        assert!(artifacts.cleanup().is_empty());
    }

    #[test]
    fn a_failed_asset_result_carries_its_message_as_the_operation_failure_detail() {
        let result = AssetExecutionResult::failed(AssetExecutionFailure::SaveFailed, "save failed")
            .with_mutation(MutationState::Committed)
            .with_safe_to_continue(false)
            .with_path("textures/a.dds")
            .with_operation("save_texture")
            .with_service_detail("backend detail");

        let failure = result
            .outcome()
            .failure()
            .expect("a failed result carries an Operation Failure");
        assert_eq!(failure.category(), AssetExecutionFailure::SaveFailed);
        assert_eq!(failure.detail(), "save failed");
        assert_eq!(result.message(), "save failed");
        assert_eq!(result.outcome().mutation(), MutationState::Committed);
        assert!(!result.outcome().safe_to_continue());
        assert_eq!(result.operation(), "save_texture");
        assert_eq!(result.affected_path(), Path::new("textures/a.dds"));
        assert_eq!(result.service_detail(), "backend detail");

        let success = AssetExecutionResult::success(CompletedMutation::Committed);
        assert_eq!(
            success.outcome(),
            &AttemptOutcome::success(CompletedMutation::Committed)
        );
        assert_eq!(success.message(), "");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "failure-only builder")]
    fn a_failure_only_builder_on_a_successful_asset_result_trips_a_debug_assertion() {
        let _ = AssetExecutionResult::success(CompletedMutation::None)
            .with_mutation(MutationState::PartialOrUnknown);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "failure-only builder")]
    fn a_continuation_builder_on_a_successful_asset_result_trips_a_debug_assertion() {
        let _ = AssetExecutionResult::success(CompletedMutation::Committed)
            .with_safe_to_continue(false);
    }
}
