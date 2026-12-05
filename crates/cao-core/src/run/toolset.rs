//! The Run Toolset: the Asset attempt port, Archive seams and Archive Rules
//! one Optimization Run's work goes through, built by Preparing from the same
//! profile read as its Routing Policy.
//!
//! The configuration provider returns a mode-agnostic [`RunToolset`] beside
//! the [`SelectedProfile`](crate::run::SelectedProfile), built through
//! [`RunToolset::new`] from the Asset attempt port, the run's
//! [`ArchiveSeams`] and its [`ArchiveRules`]. Once Preparing compiles the
//! Routing Policy, the Run Executor binds the run's Execution Mode once
//! through [`RunToolset::bind_mode`], producing a crate-private
//! [`BoundToolset`], so providers never echo the mode back and a mismatched
//! mode is unrepresentable. The Toolset carries no Work Choices: the Run
//! Executor hands extraction and Archive Finalization their choices from the
//! run's Run Request.
//!
//! [`BoundToolset`] is the only way to the Archive work, and owns the Apply
//! vs Dry Run split for both Extracting Archives and Archive Finalization.
//! The Run Executor reaches it through crate-private steps, in phase order:
//! Archive discovery's preflight ([`BoundToolset::preflight_archives`]),
//! Archive extraction ([`BoundToolset::extract_archives`]) and Archive
//! Finalization ([`BoundToolset::finalize_archives`]). Each calls core's
//! crate-private work functions over the seams, the Archive Rules and the
//! run's Capacity Check.
//!
//! Under Apply, [`BoundToolset`] extracts planned Archives over the reader
//! and the Capacity Check, offers each Routed Asset to the Asset attempt
//! port, and runs Archive Finalization over the writer, reader, Archive Rules
//! and the Capacity Check. Under Dry Run, it calls only the read seams
//! (`ArchiveReader::list_entries` and the volume probe for its Capacity
//! Check), never extraction, `ArchiveWriter::write` or a commit, and records
//! Planned Archive Work and its Application Log lines for both phases.
//! Observation goes only through the Run Observation Sink and cancellation
//! only through the run's token.
//!
//! [`BoundToolset`] holds the run's one Capacity Check state: each Mod Root's
//! volume identity is looked up the first time any of those checks asks for
//! it and frozen for the rest of the run, so preflight, extraction and
//! Archive Finalization agree on volume grouping.
//!
//! Each panic is contained once, by the module that owns its rule: the
//! executor turns an Asset attempt's into an unsafe Operation Failure with
//! unknown mutation, Archive extraction classifies its own by how far the
//! attempt got, and Archive Finalization turns its own into an Unexpected
//! Exception that forbids continuation (or a planning Run Failure under Dry
//! Run). The Capacity Check owns the volume probe's panics wherever it runs,
//! in the preflight, the extraction recheck and Archive Finalization: a probe
//! that cannot answer, even by panicking, gives an unknown answer, which
//! never fails the check, so a probe panic is never Run Work Escaped, an
//! extraction failure or an Unexpected Exception.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use cao_archive_rules::ArchiveRules;

use crate::Error;
use crate::execution::AssetExecutionResult;
use crate::routing::{ExecutionMode, RoutedAsset};
use crate::run::archives::{self, Preflight, RootArchives, preflight};
use crate::run::capacity::{CapacityCheck, FrozenVolumes};
use crate::run::finalization;
use crate::run::{
    ArchiveExtractionPlan, ArchiveFinalizationChoices, ArchivePrecedence, ArchiveReader,
    ArchiveWriter, CancellationToken, MutableRunEvidence, PlannedArchiveExtraction, RunDiagnostic,
    RunPhase, RunPhaseRecord, RunPreparation, SourceCleanup, TemporaryArtifactRegistry,
    VolumeProbe,
};

/// Cancellation observed while an Asset backend initialized, before any attempt existed.
///
/// Initialization is read-only, so the run records cancellation without
/// inventing an attempt or a mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetInitializationCancelled;

/// Executes one Routed Asset against its frozen Mod Root.
///
/// The production adapter is
/// [`AssetAttemptAdapter`](crate::run::AssetAttemptAdapter); a panic is contained
/// by the executor as an unsafe Operation Failure with unknown mutation.
pub trait AssetAttemptPort {
    /// Attempts `asset` against its frozen canonical `mod_root`, staging any
    /// output through `artifacts`, the run's Temporary Ownership registry,
    /// which is lent per call. Run Diagnostics handed to `retain` are kept
    /// and published with the run's other deferred diagnostics.
    ///
    /// # Errors
    /// [`AssetInitializationCancelled`] when cancellation was observed while
    /// the backend initialized, before any attempt existed.
    fn attempt(
        &mut self,
        asset: &RoutedAsset,
        mod_root: &Path,
        artifacts: &mut TemporaryArtifactRegistry,
        stop: &CancellationToken,
        retain: &mut dyn FnMut(RunDiagnostic),
    ) -> Result<AssetExecutionResult, AssetInitializationCancelled>;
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

/// The Asset attempt port, Archive seams and Archive Rules one Optimization
/// Run's work goes through, built by Preparing from the same profile read as
/// its Routing Policy.
///
/// It is owned by the run for its whole traversal and used only on the Run
/// Worker, so its ports need not be `Send`. A Dry Run calls only the read
/// seams (`ArchiveReader::list_entries` and the volume probe for its Capacity
/// Check), never extraction, `ArchiveWriter::write` or a commit.
///
/// Its fields are private: every Toolset is built by [`RunToolset::new`],
/// so its single reader serves Archive discovery, extraction and Archive
/// Finalization by construction. It carries no Execution Mode: the Run
/// Executor binds the compiled Routing Policy's mode once after Preparing via
/// [`RunToolset::bind_mode`].
pub struct RunToolset {
    /// Executes each Routed Asset.
    asset_attempt: Box<dyn AssetAttemptPort>,
    /// The seams core assembles Archive discovery, extraction and Archive
    /// Finalization over.
    seams: ArchiveSeams,
    /// The game's Archive Rules (classification, naming, splitting and merging).
    archive_rules: ArchiveRules,
}

impl RunToolset {
    /// A mode-agnostic Run Toolset whose Asset attempts go through
    /// `asset_attempt`, whose Archive I/O goes through `seams`, and whose
    /// Archive planning uses `archive_rules`.
    ///
    /// The Run Executor binds the run's Execution Mode once after Preparing,
    /// so every Capacity Check and Archive phase of the run follows the
    /// compiled Routing Policy's mode without configuration providers echoing
    /// it back. The seams' single reader therefore serves Archive discovery,
    /// extraction and finalization alike.
    pub fn new(
        asset_attempt: Box<dyn AssetAttemptPort>,
        seams: ArchiveSeams,
        archive_rules: ArchiveRules,
    ) -> Self {
        Self {
            asset_attempt,
            seams,
            archive_rules,
        }
    }

    /// Binds this Toolset to `mode`, the compiled Routing Policy's Execution
    /// Mode, creating the mode-aware [`BoundToolset`] that runs every work
    /// phase of the Optimization Run.
    pub(crate) fn bind_mode(self, mode: ExecutionMode) -> BoundToolset {
        BoundToolset {
            asset_attempt: self.asset_attempt,
            seams: self.seams,
            archive_rules: self.archive_rules,
            volumes: FrozenVolumes::default(),
            mode,
        }
    }
}

/// A [`RunToolset`] bound once by the Run Executor to the compiled Routing
/// Policy's Execution Mode, owning the run's frozen volume identities and the
/// Apply vs Dry Run Archive phases.
pub(crate) struct BoundToolset {
    /// Executes each Routed Asset.
    asset_attempt: Box<dyn AssetAttemptPort>,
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

impl BoundToolset {
    /// The port each Routed Asset is attempted through.
    pub(crate) fn asset_attempt(&mut self) -> &mut dyn AssetAttemptPort {
        &mut *self.asset_attempt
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
