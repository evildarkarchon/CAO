//! The Run Toolset: the Asset backend factory, Archive seams and Archive Rules
//! one Optimization Run's work goes through, built by Preparing from the same
//! profile read as its Routing Policy.
//!
//! The configuration provider returns a mode-agnostic [`RunToolset`] beside
//! the [`SelectedProfile`](crate::run::SelectedProfile), built through
//! [`RunToolset::new`] from an [`AssetBackendFactory`], the run's
//! [`ArchiveSeams`] and its [`ArchiveRules`]. Once Preparing compiles the
//! Routing Policy, the Run Executor binds the run's Execution Mode once
//! through [`RunToolset::bind_mode`], producing a crate-private
//! [`BoundToolset`], so providers never echo the mode back and a mismatched
//! mode is unrepresentable. The Toolset carries no Work Choices: the Run
//! Executor hands extraction and Archive Finalization their choices from the
//! run's Run Request.
//!
//! [`BoundToolset`] is the only way to the run's Asset and Archive work, and
//! owns the Apply vs Dry Run split across Extracting Archives, Processing
//! Assets and Archive Finalization. The Run Executor reaches it through
//! crate-private steps, in phase order: Archive discovery's preflight
//! ([`BoundToolset::preflight_archives`]), Archive extraction
//! ([`BoundToolset::extract_archives`]), Asset processing
//! ([`BoundToolset::process_assets`]) and Archive Finalization
//! ([`BoundToolset::finalize_archives`]). Each calls core's crate-private work
//! functions over the seams, the Archive Rules and the run's Capacity Check.
//!
//! Under Apply, [`BoundToolset`] extracts planned Archives over the reader
//! and the Capacity Check, creates the Asset Execution Backend lazily on the
//! first in-root Routed Asset and runs each Routed Asset through core's Asset
//! Executor, `attempt_finished` notification and Quarantine, and runs Archive
//! Finalization over the writer, reader, Archive Rules and the Capacity Check.
//! Under Dry Run, it evaluates Routed Assets without staging or Quarantine and
//! calls only the Archive read seams (`ArchiveReader::list_entries` and the
//! volume probe for its Capacity Check), never extraction,
//! `ArchiveWriter::write` or a commit, recording Planned Archive Work and its
//! Application Log lines for both Archive phases. Observation goes only
//! through the Run Observation Sink and cancellation only through the run's
//! token.
//!
//! [`BoundToolset`] holds the run's one Capacity Check state: each Mod Root's
//! volume identity is looked up the first time any of those checks asks for
//! it and frozen for the rest of the run, so preflight, extraction and
//! Archive Finalization agree on volume grouping.
//!
//! Each panic is contained once, by the module that owns its rule:
//! [`BoundToolset::process_assets`] turns an Asset backend creation, execution
//! or notification panic into an unsafe Operation Failure with unknown
//! mutation, Archive extraction classifies its own by how far the attempt got,
//! and Archive Finalization turns its own into an Unexpected Exception that
//! forbids continuation (or a planning Run Failure under Dry Run). The
//! Capacity Check owns the volume probe's panics wherever it runs, in the
//! preflight, the extraction recheck and Archive Finalization: a probe that
//! cannot answer, even by panicking, gives an unknown answer, which never
//! fails the check, so a probe panic is never Run Work Escaped, an extraction
//! failure or an Unexpected Exception.

use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cao_archive_rules::ArchiveRules;

use crate::Error;
use crate::execution::{
    AssetExecutionBackend, AssetExecutionFailure, AssetExecutionResult, AssetExecutor,
    MutationState, quarantine_failed_load,
};
use crate::routing::{ExecutionMode, OptimizerTarget, RoutedAsset, RoutingLedger};
use crate::run::archives::{self, Preflight, RootArchives, preflight};
use crate::run::capacity::{CapacityCheck, FrozenVolumes};
use crate::run::executor::Stop;
use crate::run::finalization;
use crate::run::{
    ArchiveExtractionPlan, ArchiveFinalizationChoices, ArchivePrecedence, ArchiveReader,
    ArchiveWriter, CancellationToken, MutableRunEvidence, PlannedArchiveExtraction,
    RoutedAssetAttempt, RunDiagnostic, RunPhase, RunPhaseRecord, RunPreparation, SourceCleanup,
    TemporaryArtifactRegistry, VolumeProbe, take_panic_message,
};

/// What an [`AssetBackendFactory`] produced when it was not stopped by an error.
pub enum BackendCreation {
    /// The backend, with the Run Diagnostics its creation observed (such as an
    /// unreadable plugin), for the caller to retain.
    Created {
        backend: Box<dyn AssetExecutionBackend>,
        diagnostics: Vec<RunDiagnostic>,
    },
    /// Cancellation was observed while the backend initialized, before any
    /// attempt existed.
    Cancelled,
}

/// Why an [`AssetBackendFactory`] could not create its backend, such as COM
/// failing to initialize, with the Run Diagnostics creation observed before
/// it failed.
#[derive(Debug)]
pub struct BackendCreationError {
    /// The cause; its text becomes the attempt's failure message.
    pub error: Box<dyn std::error::Error>,
    /// The Run Diagnostics creation observed before it failed (such as an
    /// unreadable plugin), for the caller to retain all the same.
    pub diagnostics: Vec<RunDiagnostic>,
}

impl BackendCreationError {
    /// A creation failure caused by `error` that observed no Run Diagnostic.
    pub fn new(error: impl Into<Box<dyn std::error::Error>>) -> Self {
        Self {
            error: error.into(),
            diagnostics: Vec::new(),
        }
    }

    /// The same failure, carrying the Run Diagnostics creation observed
    /// before it failed.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: Vec<RunDiagnostic>) -> Self {
        self.diagnostics = diagnostics;
        self
    }
}

/// Creates the Asset Execution Backend of one run, on the Run Worker.
///
/// The Run Toolset calls it lazily, on the first Routed Asset attributed to a
/// prepared Mod Root, so a run with nothing to process initializes no backend
/// and creation runs after Archive extraction.
pub trait AssetBackendFactory {
    /// Creates the run's backend, observing `stop` during any lengthy
    /// initialization.
    ///
    /// # Errors
    /// A [`BackendCreationError`] when no backend can be created; the Run
    /// Toolset retains its Run Diagnostics and contains it as an unsafe
    /// Operation Failure.
    fn create(&mut self, stop: &CancellationToken)
    -> Result<BackendCreation, BackendCreationError>;
}

/// The Archive seams one Optimization Run's Archive work goes through: the
/// lower I/O seams core assembles extraction and Archive Finalization over.
///
/// The one `reader` serves Archive discovery, extraction and Archive
/// Finalization for the whole run.
pub struct ArchiveSeams {
    /// Reads Archive manifests and entries, and verifies packed Archives.
    pub reader: Arc<dyn ArchiveReader>,
    /// Samples free space and groups Mod Roots by volume for the Capacity
    /// Check, in the preflight, extraction and Archive Finalization.
    ///
    /// The run's Capacity Check is its only caller in core: no Archive work
    /// samples it directly, so every check groups Mod Roots by the volume
    /// identities the run froze.
    pub volume_probe: Arc<dyn VolumeProbe>,
    /// Writes planned Archives during Archive Finalization.
    pub writer: Arc<dyn ArchiveWriter>,
}

/// The Asset backend factory, Archive seams and Archive Rules one Optimization
/// Run's work goes through, built by Preparing from the same profile read as
/// its Routing Policy.
///
/// It is owned by the run for its whole traversal and used only on the Run
/// Worker, so its seams need not be `Send`. A Dry Run evaluates Routed Assets
/// without staging or Quarantine and calls only the Archive read seams
/// (`ArchiveReader::list_entries` and the volume probe for its Capacity
/// Check), never extraction, `ArchiveWriter::write` or a commit.
///
/// Its fields are private: every Toolset is built by [`RunToolset::new`],
/// so its single reader serves Archive discovery, extraction and Archive
/// Finalization by construction. It carries no Execution Mode: the Run
/// Executor binds the compiled Routing Policy's mode once after Preparing.
pub struct RunToolset {
    /// Creates the run's Asset Execution Backend lazily on the first in-root
    /// Routed Asset.
    asset_factory: Box<dyn AssetBackendFactory>,
    /// The seams core assembles Archive discovery, extraction and Archive
    /// Finalization over.
    seams: ArchiveSeams,
    /// The game's Archive Rules (classification, naming, splitting and merging).
    archive_rules: ArchiveRules,
}

impl RunToolset {
    /// A mode-agnostic Run Toolset whose Asset backend is created lazily
    /// through `asset_factory`, whose Archive I/O goes through `seams`, and
    /// whose Archive planning uses `archive_rules`.
    ///
    /// The Run Executor binds the run's Execution Mode once after Preparing,
    /// so every Capacity Check and Archive phase of the run follows the
    /// compiled Routing Policy's mode without configuration providers echoing
    /// it back. The seams' single reader therefore serves Archive discovery,
    /// extraction and finalization alike.
    pub fn new(
        asset_factory: Box<dyn AssetBackendFactory>,
        seams: ArchiveSeams,
        archive_rules: ArchiveRules,
    ) -> Self {
        Self {
            asset_factory,
            seams,
            archive_rules,
        }
    }

    /// Binds this Toolset to `mode`, the compiled Routing Policy's Execution
    /// Mode, creating the mode-aware [`BoundToolset`] that runs every work
    /// phase of the Optimization Run.
    pub(crate) fn bind_mode(self, mode: ExecutionMode) -> BoundToolset {
        BoundToolset {
            asset_factory: self.asset_factory,
            asset_backend: None,
            seams: self.seams,
            archive_rules: self.archive_rules,
            volumes: FrozenVolumes::default(),
            mode,
        }
    }
}

/// A [`RunToolset`] bound once by the Run Executor to the compiled Routing
/// Policy's Execution Mode, owning lazy Asset backend initialization, the
/// run's frozen volume identities, and the Processing Assets, Extracting
/// Archives, and Archive Finalization phases.
pub(crate) struct BoundToolset {
    /// Creates the run's Asset Execution Backend lazily on the first in-root
    /// Routed Asset.
    asset_factory: Box<dyn AssetBackendFactory>,
    /// The run's Asset Execution Backend, created once and reused across every
    /// Routed Asset in the run.
    asset_backend: Option<Box<dyn AssetExecutionBackend>>,
    /// The seams core assembles Archive discovery, extraction and Archive
    /// Finalization over.
    seams: ArchiveSeams,
    /// The game's Archive Rules (classification, naming, splitting and merging).
    archive_rules: ArchiveRules,
    /// The volume identities every Capacity Check of the run shares, so each
    /// Mod Root's volume is looked up at most once per run.
    volumes: FrozenVolumes,
    /// The run's Execution Mode, bound once from the compiled Routing Policy.
    mode: ExecutionMode,
}

/// Constructs the shared unsafe `BackendException` Operation Failure shape for
/// out-of-root Routed Assets, backend creation failures, and contained panics.
fn backend_exception(path: &Path, message: impl Into<String>) -> AssetExecutionResult {
    AssetExecutionResult::failed(AssetExecutionFailure::BackendException, message)
        .with_mutation(MutationState::PartialOrUnknown)
        .with_safe_to_continue(false)
        .with_path(path)
}

/// Outcome of one [`BoundToolset::attempt_asset`] step.
enum AttemptStep {
    /// The attempt finished (whether it succeeded or failed, safely or not)
    /// and must be recorded in Run Evidence.
    Completed(AssetExecutionResult),
    /// The backend factory observed cancellation during initialization before
    /// any attempt existed.
    BackendCancelled,
}

/// The Mod Root an Asset is attributed to: the longest prepared root
/// containing it once links are resolved.
///
/// Resolution happens as the attempt starts, before it can remove a converted
/// source, so a folder swapped for a link after discovery is attributed to
/// the root it really leads into, or to none. A path that cannot be resolved
/// is attributed by its own spelling.
fn attributed_mod_root<'p>(path: &Path, mod_roots: &'p [PathBuf]) -> Option<&'p PathBuf> {
    let resolved = cao_winfs::weakly_canonical(path).unwrap_or_else(|_| path.to_path_buf());
    mod_roots
        .iter()
        .filter(|root| resolved.starts_with(root))
        .max_by_key(|root| root.as_os_str().len())
}

impl BoundToolset {
    /// Runs the Processing Assets phase: opens it with `ledger` and executes
    /// every Routed Asset in Texture, Mesh, Animation order, recording each
    /// completed attempt through the phase's handle before reporting it.
    ///
    /// Mod Root attribution runs before lazy backend creation, so an
    /// out-of-root Routed Asset fails immediately without initializing a
    /// backend. For the first attributed Routed Asset, the backend is created
    /// once through `asset_factory` and reused for every subsequent attempt;
    /// creation diagnostics are retained once whether creation succeeds or
    /// fails. Each attempt runs `AssetExecutor`, then notifies
    /// `AssetExecutionBackend::attempt_finished` with the executor's own
    /// pre-Quarantine result, then applies Quarantine.
    ///
    /// Cancellation is observed before each attempt and once more after the
    /// last; an attempt in flight always finishes. Panics during creation,
    /// execution, notification, or Quarantine are contained here as unsafe
    /// `BackendException` Operation Failures with unknown mutation. A backend
    /// initialization cancellation stops the phase without inventing an
    /// attempt, returning [`Stop::BackendCancelled`].
    ///
    /// # Errors
    /// Only a Run Evidence invariant violation.
    pub(crate) fn process_assets(
        &mut self,
        preparation: &RunPreparation,
        evidence: &mut MutableRunEvidence<'_>,
        ledger: RoutingLedger,
        artifacts: &mut TemporaryArtifactRegistry,
        stop: &CancellationToken,
    ) -> Result<ControlFlow<Stop>, Error> {
        // The evidence retains the ledger it opens Processing Assets with; this
        // copy lets the loop iterate it while the handle records attempts.
        let mut assets = evidence.open_processing_assets(ledger.clone())?;
        for target in [
            OptimizerTarget::Texture,
            OptimizerTarget::Mesh,
            OptimizerTarget::Animation,
        ] {
            for asset in ledger.routed_assets_for(target) {
                if stop.is_cancelled() {
                    return Ok(ControlFlow::Break(Stop::Halted));
                }
                let path = asset.execution_path();
                let attempt = match attributed_mod_root(path, preparation.mod_roots()) {
                    None => (
                        PathBuf::new(),
                        backend_exception(path, "Routed Asset is outside prepared Mod Roots"),
                    ),
                    Some(mod_root) => {
                        // Creation diagnostics are retained, not published
                        // inline, so they publish with the run's other
                        // deferred diagnostics.
                        let mut retain =
                            |diagnostic: RunDiagnostic| assets.retain_diagnostic(diagnostic);
                        match catch_unwind(AssertUnwindSafe(|| {
                            self.attempt_asset(asset, mod_root, artifacts, stop, &mut retain)
                        })) {
                            Ok(AttemptStep::Completed(result)) => (mod_root.clone(), result),
                            Ok(AttemptStep::BackendCancelled) => {
                                // The backend reported cancellation during
                                // initialization; `stop` need not show it, so
                                // the stop carries it to the executor's one
                                // sample at Safety Cleanup.
                                return Ok(ControlFlow::Break(Stop::BackendCancelled));
                            }
                            // A panic cannot establish whether durable bytes were committed.
                            Err(payload) => (
                                mod_root.clone(),
                                backend_exception(path, take_panic_message(payload)),
                            ),
                        }
                    }
                };
                let (mod_root, result) = attempt;
                let safe_to_continue = result.safe_to_continue();
                assets.record(RoutedAssetAttempt {
                    mod_root,
                    asset: asset.clone(),
                    result,
                })?;
                // A failed attempt still completes progress, but uncertain mutation
                // makes every later attempt and Archive Finalization unsafe.
                if !safe_to_continue {
                    return Ok(ControlFlow::Break(Stop::Halted));
                }
            }
        }
        // Cancellation raised during the last attempt has no later loop head to
        // observe it, and a finalizer need not check it either.
        Ok(if stop.is_cancelled() {
            ControlFlow::Break(Stop::Halted)
        } else {
            ControlFlow::Continue(())
        })
    }

    /// Lazily initializes the Asset Execution Backend, executes `asset`
    /// through `AssetExecutor`, notifies `attempt_finished` before Quarantine,
    /// and applies Quarantine.
    fn attempt_asset(
        &mut self,
        asset: &RoutedAsset,
        mod_root: &Path,
        artifacts: &mut TemporaryArtifactRegistry,
        stop: &CancellationToken,
        retain: &mut dyn FnMut(RunDiagnostic),
    ) -> AttemptStep {
        let backend = match &mut self.asset_backend {
            Some(backend) => backend.as_mut(),
            empty => match self.asset_factory.create(stop) {
                Ok(BackendCreation::Created {
                    backend,
                    diagnostics,
                }) => {
                    diagnostics.into_iter().for_each(retain);
                    empty.insert(backend).as_mut()
                }
                Ok(BackendCreation::Cancelled) => return AttemptStep::BackendCancelled,
                // Without a backend the Asset was never loaded, so there is
                // nothing to notify or quarantine. Diagnostics observed before
                // failure are still retained before recording the unsafe failure.
                Err(BackendCreationError { error, diagnostics }) => {
                    diagnostics.into_iter().for_each(retain);
                    return AttemptStep::Completed(backend_exception(
                        asset.execution_path(),
                        error.to_string(),
                    ));
                }
            },
        };
        let result = AssetExecutor::new(backend).execute(asset, artifacts, mod_root);
        // Notified before Quarantine so the backend observes the executor's
        // own result while the source file is still in place.
        backend.attempt_finished(asset, &result);
        AttemptStep::Completed(quarantine_failed_load(asset, result))
    }

    /// The run's Capacity Check: the seams' volume probe over the volume
    /// identities the whole run shares, built with the run's Execution Mode.
    ///
    /// A check borrows its probe, and the Toolset owns the probe through the
    /// seams' `Arc`, so it cannot also hold a check borrowing from itself.
    /// It holds the frozen volumes and the mode instead and hands each phase
    /// a check over them; every such check therefore behaves as the run's
    /// one check.
    fn capacity_check(&self) -> CapacityCheck<'_> {
        CapacityCheck::sharing(&*self.seams.volume_probe, &self.volumes, self.mode)
    }

    /// Runs Archive discovery's all-or-nothing preflight over `roots` through
    /// the seams' reader and the run's Capacity Check.
    ///
    /// Nothing on disk changes; see [`preflight`] for what is checked. A
    /// probe that panics gives the Capacity Check an unknown answer rather
    /// than escaping the run's work.
    pub(crate) fn preflight_archives(
        &self,
        roots: Vec<RootArchives>,
        precedence: &ArchivePrecedence,
        stop: &CancellationToken,
    ) -> Preflight {
        preflight(
            roots,
            precedence,
            &*self.seams.reader,
            &self.capacity_check(),
            stop,
        )
    }

    /// Runs the Extracting Archives phase over `plans` with `cleanup`, the
    /// Run Request's Archive extraction choice, recording its facts into
    /// `evidence` and logging to the Application Log.
    ///
    /// Under Apply, opens the phase against `plans.len()`, extracts each
    /// planned Archive in order through [`archives::extract_archive`], logs
    /// each success to the Application Log, and records every completed
    /// attempt before reporting it. Extraction stops after any attempt whose
    /// Attempt Outcome is not safe to continue.
    ///
    /// Under Dry Run, records the phase as Planned, logs what the Apply run
    /// would extract, and retains one Planned Archive Work fact per plan
    /// without touching the extraction seams or staging.
    ///
    /// Cancellation is observed before and after the phase is recorded,
    /// between attempts and after the last one. Returns `Continue` when the
    /// phase completed and the run may continue, or `Break` when stopped by
    /// cancellation or an unsafe attempt.
    ///
    /// # Errors
    /// Only a Run Evidence invariant violation.
    pub(crate) fn extract_archives(
        &self,
        plans: &[ArchiveExtractionPlan],
        cleanup: SourceCleanup,
        evidence: &mut MutableRunEvidence<'_>,
        artifacts: &mut TemporaryArtifactRegistry,
        stop: &CancellationToken,
    ) -> Result<ControlFlow<()>, Error> {
        if stop.is_cancelled() {
            return Ok(ControlFlow::Break(()));
        }
        match self.mode {
            ExecutionMode::Apply => {
                let mut extraction = evidence.open_archive_extraction(plans.len())?;
                if stop.is_cancelled() {
                    return Ok(ControlFlow::Break(()));
                }
                if plans.is_empty() {
                    // No attempt ran, so there is none to re-sample
                    // cancellation after: the checks around this phase's
                    // record observe it.
                    return Ok(ControlFlow::Continue(()));
                }
                for plan in plans {
                    // Cancellation observed between attempts stops extraction.
                    if stop.is_cancelled() {
                        return Ok(ControlFlow::Break(()));
                    }
                    let mut attempt = archives::extract_archive(
                        &self.seams,
                        &self.capacity_check(),
                        plan,
                        cleanup,
                        artifacts,
                    );
                    if attempt.succeeded() {
                        // Logged from this module so the debug Application
                        // Log layout records `cao_core::run::toolset`.
                        log::info!(
                            "BSA successfully extracted: {}",
                            plan.archive_path.display()
                        );
                    }
                    // The attempt's own continuation claim is retained in its
                    // Attempt Outcome for diagnosis, but the stop follows the
                    // shared verdict, so partial mutation stops the run
                    // regardless.
                    let unsafe_attempt = !attempt.safe_to_continue();
                    attempt.mod_root = plan.mod_root.clone();
                    extraction.record(attempt)?;
                    if unsafe_attempt {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                // Re-sampled after the final attempt and its progress record,
                // so cancellation during the last Archive still skips the
                // definitive pass.
                Ok(if stop.is_cancelled() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }
            ExecutionMode::DryRun => {
                evidence.record_phase(RunPhaseRecord::planned(RunPhase::ExtractingArchives))?;
                if stop.is_cancelled() {
                    return Ok(ControlFlow::Break(()));
                }
                for plan in plans {
                    // The files the extraction would add are the entries the
                    // Archive wins, not its whole manifest.
                    log::info!(
                        "would extract {} into {} ({} files)",
                        plan.archive_path.display(),
                        plan.mod_root.display(),
                        plan.merge_entries.len()
                    );
                    evidence.record_planned_extraction(PlannedArchiveExtraction {
                        archive_path: plan.archive_path.clone(),
                        mod_root: plan.mod_root.clone(),
                        entry_count: plan.entries.len(),
                        winner_count: plan.merge_entries.len(),
                        estimated_capacity_bytes: plan.estimated_capacity_bytes,
                        deletes_source_archive: cleanup == SourceCleanup::Remove,
                    })?;
                }
                Ok(if stop.is_cancelled() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }
        }
    }

    /// Runs the Archive Finalization phase through
    /// [`finalization::finalize_archives`] over the seams, the run's Archive
    /// Rules and Capacity Check, in this Toolset's Execution Mode, with
    /// `choices`, the Run Request's Archive Finalization choices.
    ///
    /// Under Apply, opens the executed phase, executes outputs, maintains
    /// Loading Plugins, prunes empty directories and finishes the phase.
    /// Under Dry Run, records the phase as Planned, plans outputs, runs the
    /// before-creation Capacity Check without mutating anything, and records
    /// warnings, Planned Archive Work and Application Log lines.
    ///
    /// Archive Finalization contains its own panics, so callers need no
    /// second layer.
    ///
    /// # Errors
    /// As [`finalization::finalize_archives`]: a Run Evidence invariant
    /// violation.
    pub(crate) fn finalize_archives(
        &self,
        preparation: &RunPreparation,
        choices: &ArchiveFinalizationChoices,
        evidence: &mut MutableRunEvidence<'_>,
        artifacts: &mut TemporaryArtifactRegistry,
        stop: &CancellationToken,
    ) -> Result<(), Error> {
        self.finalize_archives_impl(preparation, choices, evidence, artifacts, stop, &|| {
            stop.is_cancelled()
        })
    }

    /// Test-only seam allowing unit tests in `finalization::tests` to supply
    /// a custom cancellation poll inside Archive Finalization while still
    /// checking `stop` right after phase entry.
    #[cfg(test)]
    pub(crate) fn finalize_archives_with_cancel(
        &self,
        preparation: &RunPreparation,
        choices: &ArchiveFinalizationChoices,
        evidence: &mut MutableRunEvidence<'_>,
        artifacts: &mut TemporaryArtifactRegistry,
        stop: &CancellationToken,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), Error> {
        self.finalize_archives_impl(preparation, choices, evidence, artifacts, stop, cancelled)
    }

    fn finalize_archives_impl(
        &self,
        preparation: &RunPreparation,
        choices: &ArchiveFinalizationChoices,
        evidence: &mut MutableRunEvidence<'_>,
        artifacts: &mut TemporaryArtifactRegistry,
        stop: &CancellationToken,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), Error> {
        finalization::finalize_archives(
            &self.seams,
            &self.archive_rules,
            &self.capacity_check(),
            self.mode,
            choices,
            preparation,
            evidence,
            artifacts,
            stop,
            cancelled,
        )
    }
}
