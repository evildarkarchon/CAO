//! Archive Finalization: the Run Phase that packs Loose Assets into new
//! Archives and maintains their Loading Plugins under Apply, and under Dry
//! Run plans its output Archives, runs the Apply run's Capacity Check over
//! them without failing, and stops.
//!
//! Both modes share one entry point ([`finalize_archives`]), one planning
//! step, and one before-creation Capacity Check. Archive Rules
//! (`cao-archive-rules`) run directly in-process for classification, naming,
//! splitting and merging; Archives are written only through the
//! [`ArchiveWriter`](crate::run::ArchiveWriter) seam and read back only
//! through the [`ArchiveReader`](crate::run::ArchiveReader), so none of this
//! needs `ba2`.
//!
//! Under Apply, when the Routing Policy requests Archive creation, the phase
//! freezes an output plan for every Mod Root without mutating anything,
//! checks staging capacity per volume, then runs one atomic attempt per
//! output: write and no-replace publication of the Archive, its Loading
//! Plugin, then packed source cleanup. Loading Plugins of existing Archives
//! are maintained after the last output. Empty directories are pruned whether
//! or not Archive creation is requested. Under Dry Run, the phase records
//! itself as Planned, runs the same planning and before-creation Capacity
//! Check without mutating or pruning anything, records the resulting warnings
//! and Planned Archive Work, and writes its "would create" Application Log
//! lines.

mod attempt;
mod planning;
mod plugins;
mod scan;
#[cfg(test)]
mod tests;

use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::MetadataExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use cao_archive_rules::ArchiveRules;
use cao_winfs::is_reparse_point;

use crate::execution::MutationState;
use crate::routing::{ExecutionMode, RequestedWork};
use crate::run::capacity::{
    CapacityCheck, CapacityShortage, CreationCapacityVerdict, Demand, record_capacity_warning,
};
use crate::run::staging::has_staging_component;
use crate::run::{
    ArchiveFinalizationHandle, ArchiveSeams, ByteSize, CancellationToken, MutableRunEvidence,
    OutputPlanBasis, PlannedOutputArchive, RunDiagnostic, RunDiagnosticCode, RunFailure,
    RunFailureCode, RunPhase, RunPhaseRecord, RunPreparation, TemporaryArtifactRegistry,
    take_panic_message,
};
use crate::{AttemptOutcome, Error, OperationFailure};

use attempt::attempt_output;
use planning::{
    FinalizationPlan, PlanningCancelled, UnplannedRoot, describe_case_twins, plan_finalization,
};
use plugins::maintain_existing_loading_plugins;

/// Why Archive Finalization, or one of its output attempts, failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveFinalizationFailure {
    /// A Capacity Check found too little space before any mutation.
    InsufficientCapacity,
    /// The Archive could not be written to staging.
    WriteFailed,
    /// The staged Archive could not be published.
    CommitFailed,
    /// A Loading Plugin could not be found or created.
    PluginCreationFailed,
    /// A packed source could not be removed.
    SourceCleanupFailed,
    /// Planning could not plan one or more Mod Roots, such as one with a
    /// directory that cannot be read. Planning only reads, so those roots
    /// are unchanged; they get no output, Loading Plugin maintenance or
    /// pruning, while every other root is finalized. Safe to continue.
    PlanningFailed,
    /// The phase failed outside any attempt it could classify.
    UnexpectedException,
}

/// One complete output attempt, including durable mutation after a cleanup failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFinalizationAttempt {
    /// The planned output Archive.
    pub archive_path: PathBuf,
    /// The frozen plan's canonical Mod Root, independent of directory depth.
    pub mod_root: PathBuf,
    /// What the attempt left behind: its mutation, its Operation Failure if
    /// it failed, and whether the run may continue after it. Public because
    /// the Attempt Outcome protects its own invariants.
    pub outcome: AttemptOutcome<ArchiveFinalizationFailure>,
}

impl ArchiveFinalizationAttempt {
    /// The completed attempt at `archive_path` in `mod_root`, which left
    /// `outcome` behind.
    pub fn new(
        archive_path: PathBuf,
        mod_root: PathBuf,
        outcome: AttemptOutcome<ArchiveFinalizationFailure>,
    ) -> Self {
        Self {
            archive_path,
            mod_root,
            outcome,
        }
    }

    /// Whether staging, publication, the Loading Plugin and any requested
    /// source cleanup all finished.
    pub fn succeeded(&self) -> bool {
        self.outcome.succeeded()
    }

    /// The Attempt Outcome's verdict on whether the run may start the next
    /// output after this attempt; partial or unknown mutation is never safe,
    /// whatever the producer claimed.
    pub fn safe_to_continue(&self) -> bool {
        self.outcome.safe_to_continue()
    }
}

/// The kinds of finalization effects outside planned output attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveFinalizationMutationKind {
    /// Empty directories removed from one Mod Root.
    EmptyDirectoryPruning,
    /// A Dummy Plugin published.
    PluginCreation,
}

/// One completed effect that no output attempt accounts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFinalizationMutation {
    pub mod_root: PathBuf,
    /// The plugin created, or the pruned Mod Root.
    pub path: PathBuf,
    pub kind: ArchiveFinalizationMutationKind,
    pub mutation: MutationState,
    /// How many effects this fact stands for: the directories pruned, or 1.
    pub count: usize,
}

/// The phase's evidence, owned independently of its plan and staging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFinalizationResult {
    /// Completed output attempts, in plan order.
    pub attempts: Vec<ArchiveFinalizationAttempt>,
    /// A phase-level failure, with the detail it reported. It has no output
    /// attempt and does not advance progress.
    pub failure: Option<OperationFailure<ArchiveFinalizationFailure>>,
    pub cancelled: bool,
    pub safe_to_continue: bool,
    pub mutations: Vec<ArchiveFinalizationMutation>,
}

impl ArchiveFinalizationResult {
    /// The public result of a phase that streamed `attempts` and finished
    /// with the phase-level `account`: the one place the two halves are put
    /// together, so the account's fields map onto the result's in one spot.
    pub(crate) fn from_parts(
        attempts: Vec<ArchiveFinalizationAttempt>,
        account: ArchiveFinalizationAccount,
    ) -> Self {
        let ArchiveFinalizationAccount {
            failure,
            cancelled,
            safe_to_continue,
            mutations,
        } = account;
        Self {
            attempts,
            failure,
            cancelled,
            safe_to_continue,
            mutations,
        }
    }

    /// The stable category of the phase-level failure, or `None` when the
    /// phase did not fail outside its attempts; mirrors
    /// [`AttemptOutcome::failure_category`].
    pub fn failure_category(&self) -> Option<ArchiveFinalizationFailure> {
        self.failure.as_ref().map(OperationFailure::category)
    }
}

impl Default for ArchiveFinalizationResult {
    /// No attempts, with the default phase-level account: not failed, not
    /// cancelled and safe to continue after.
    fn default() -> Self {
        Self::from_parts(Vec::new(), ArchiveFinalizationAccount::default())
    }
}

/// The phase-level account Archive Finalization finishes its phase with:
/// every field of [`ArchiveFinalizationResult`] except its attempts.
///
/// Run Evidence is the only holder of the output attempts, streamed through
/// the phase's handle as each one completes, and puts the public result
/// together from them plus this account. Crate-private, so the public result
/// keeps its shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchiveFinalizationAccount {
    /// A phase-level failure, with the detail it reported, such as a
    /// capacity shortage or the escaped panic's message. It has no output
    /// attempt and does not advance progress. Archive Finalization records
    /// it only through [`fail`](Self::fail), and the Operation Failure keeps
    /// a category from ever travelling without its detail.
    pub(crate) failure: Option<OperationFailure<ArchiveFinalizationFailure>>,
    /// Whether the phase observed cancellation; it marks the run's
    /// cancellation observed when the phase finishes.
    pub(crate) cancelled: bool,
    /// The phase-level verdict on whether the run may continue after the
    /// phase: false after an unsafe output attempt, an unsafe Loading Plugin
    /// publication, or a phase-level Unexpected Exception, whose durable
    /// effects have no reliable boundary.
    pub(crate) safe_to_continue: bool,
    /// Completed effects that no output attempt accounts for.
    pub(crate) mutations: Vec<ArchiveFinalizationMutation>,
}

impl Default for ArchiveFinalizationAccount {
    /// A phase that has not failed, been cancelled or mutated anything
    /// outside its attempts, and so is safe to continue after.
    fn default() -> Self {
        Self {
            failure: None,
            cancelled: false,
            safe_to_continue: true,
            mutations: Vec::new(),
        }
    }
}

impl ArchiveFinalizationAccount {
    /// Records `failure` as the phase-level failure. Every site that fails
    /// the phase outside an output attempt goes through here; cancellation
    /// and the continuation verdict stay the caller's to set beside it.
    pub(crate) fn fail(&mut self, failure: OperationFailure<ArchiveFinalizationFailure>) {
        self.failure = Some(failure);
    }
}

/// The run's Archive Finalization choices, captured from its options before
/// scheduling. Whether packing runs at all is the Routing Policy's Archive
/// creation request, not one of these choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveFinalizationChoices {
    /// Compress Standard and Textures Archives (`bBsaCompress`).
    pub compress: bool,
    /// Delete packed Loose Assets once their Archive is loadable (`bBsaDeleteSource`).
    pub delete_sources: bool,
    /// Create missing Dummy Plugins (`bBsaCreateDummies`). Off, no plugin is
    /// created or removed, and an output whose sources would be deleted is
    /// packed only when a plugin already loads it.
    pub create_dummy_plugins: bool,
    /// Merge Incompressible files into the Standard Archive (`bBsaMergeIncomp`).
    pub merge_incompressible: bool,
    /// Merge Textures into the Standard Archive (`bBsaMergeTexture`), unless
    /// the game keeps them separate (deviation 21).
    pub merge_textures: bool,
}

impl Default for ArchiveFinalizationChoices {
    /// The options model's defaults.
    fn default() -> Self {
        Self {
            compress: true,
            delete_sources: true,
            create_dummy_plugins: true,
            merge_incompressible: true,
            merge_textures: false,
        }
    }
}

/// Runs the Archive Finalization Run Phase over the preparation's Mod Roots
/// in `mode`, writing its facts into `evidence`. This is Archive
/// Finalization's only entry point: the mode-bound Run Toolset calls it once
/// per run for both Apply and Dry Run.
///
/// Both modes plan in-process using `rules` (`cao-archive-rules`) and run the
/// same before-creation Capacity Check through `capacity`. [`CapacityCheck`]
/// is the only caller of `seams.volume_probe`: the phase never samples the
/// probe itself, so every check and recheck groups Mod Roots by the volume
/// identities the run froze. `choices` are the run's Archive Finalization
/// choices.
///
/// The Packing Exclusions come from the Selected Profile
/// ([`SelectedProfile::packing_exclusions`]) in `preparation`. Each rule is
/// matched as a case-insensitive substring of the `/`-separated path within
/// the Mod Root.
///
/// Under Apply, the phase opens an executed Archive Finalization handle; if
/// `stop` is already cancelled once that phase record is published, the
/// unplanned handle drops so the phase reports no result. Otherwise `cancelled`
/// is polled during planning, between outputs, between Mod Roots, and inside
/// an output attempt while its Archive is written, before anything is
/// published (audit BE-8). A failure or panic of the phase's own work finishes
/// it once as a phase-level `UnexpectedException` that keeps every attempt
/// already recorded and forbids continuation. A Mod Root planning could not
/// plan is left out while the others are finalized, and the phase then fails
/// with `PlanningFailed`, which is safe to continue, unless it already failed
/// some other way.
///
/// Under Dry Run, the phase records itself as Planned and stops if `stop` is
/// cancelled or Archive creation is not requested. Otherwise it plans and
/// checks capacity without touching `seams.writer`, `seams.reader`,
/// `artifacts`, or the filesystem: a capacity shortage is logged and recorded
/// as a warning without dropping any planned output, unplanned roots and plan
/// warnings are recorded as diagnostics, every planned output is recorded as
/// Planned Archive Work under [`OutputPlanBasis::EstimateFromModRootsAsTheyAre`],
/// each output and each distinct Dummy Plugin gets a "would create"
/// Application Log line, and a contained planning panic is recorded as an
/// [`RunFailureCode::ArchiveCreationPlanningFailed`] Run Failure.
///
/// # Errors
/// Only a Run Evidence invariant violation, returned unchanged so the Run
/// Executor still performs Safety Cleanup.
///
/// [`SelectedProfile::packing_exclusions`]: crate::run::SelectedProfile::packing_exclusions
#[expect(
    clippy::too_many_arguments,
    reason = "the phase's inputs, kept separate from the seams so Archive Rules remain plain value data"
)]
pub(crate) fn finalize_archives(
    seams: &ArchiveSeams,
    rules: &ArchiveRules,
    capacity: &CapacityCheck<'_>,
    mode: ExecutionMode,
    choices: &ArchiveFinalizationChoices,
    preparation: &RunPreparation,
    evidence: &mut MutableRunEvidence<'_>,
    artifacts: &mut TemporaryArtifactRegistry,
    stop: &CancellationToken,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), Error> {
    match mode {
        ExecutionMode::Apply => finalize_apply(
            seams,
            rules,
            capacity,
            choices,
            preparation,
            evidence,
            artifacts,
            stop,
            cancelled,
        ),
        ExecutionMode::DryRun => finalize_dry_run(
            rules,
            capacity,
            choices,
            preparation,
            evidence,
            stop,
            cancelled,
        ),
    }
}

/// Runs Archive Finalization under Apply: opens the executed phase handle,
/// observes cancellation before planning, and contains any work panic so
/// streamed attempts survive in the finished phase result.
#[expect(
    clippy::too_many_arguments,
    reason = "the Apply phase's inputs, plus the cancellation token checked at phase entry"
)]
fn finalize_apply(
    seams: &ArchiveSeams,
    rules: &ArchiveRules,
    capacity: &CapacityCheck<'_>,
    choices: &ArchiveFinalizationChoices,
    preparation: &RunPreparation,
    evidence: &mut MutableRunEvidence<'_>,
    artifacts: &mut TemporaryArtifactRegistry,
    stop: &CancellationToken,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), Error> {
    let mut phase = evidence.open_archive_finalization()?;
    // Archive Finalization is a separate mutation boundary: observe
    // cancellation before it. The unplanned handle is then dropped, which
    // records nothing, so the phase reports no result.
    if stop.is_cancelled() {
        return Ok(());
    }
    // The handle and the account are owned here, outside the panic
    // containment, and only lent to the contained work: a panic after
    // planning then still finishes the phase that holds every attempt
    // streamed so far, with every mutation fact established.
    let mut account = ArchiveFinalizationAccount::default();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        run_apply_phase(
            seams,
            rules,
            capacity,
            choices,
            preparation,
            &mut phase,
            artifacts,
            cancelled,
            &mut account,
        )
    }));
    let detail = match outcome {
        Ok(Ok(())) => return phase.finish(account),
        Ok(Err(Escape::Evidence(error))) => return Err(error),
        Ok(Err(Escape::Work(detail))) => detail,
        Err(payload) => take_panic_message(payload),
    };
    // The escaped failure gives no reliable boundary for further durable
    // effects. Every attempt was already streamed into the evidence, so the
    // phase-level failure keeps them all.
    account.fail(OperationFailure::new(
        ArchiveFinalizationFailure::UnexpectedException,
        detail,
    ));
    account.safe_to_continue = false;
    phase.finish(account)
}

/// Runs Archive Finalization under Dry Run: records the phase as Planned,
/// plans outputs and runs the before-creation Capacity Check without mutating
/// anything, and records warnings, Planned Archive Work and Application Log
/// lines.
fn finalize_dry_run(
    rules: &ArchiveRules,
    capacity: &CapacityCheck<'_>,
    choices: &ArchiveFinalizationChoices,
    preparation: &RunPreparation,
    evidence: &mut MutableRunEvidence<'_>,
    stop: &CancellationToken,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), Error> {
    evidence.record_phase(RunPhaseRecord::planned(RunPhase::ArchiveFinalization))?;
    if stop.is_cancelled()
        || !preparation
            .policy()
            .requests(RequestedWork::ArchiveCreation)
    {
        return Ok(());
    }
    let plan = match catch_unwind(AssertUnwindSafe(|| {
        plan_creation(preparation, choices, rules, cancelled)
    })) {
        Ok(Ok(plan)) => plan,
        Ok(Err(PlanningCancelled)) => return Ok(()),
        Err(payload) => {
            evidence.record_failure(RunFailure::new(
                RunFailureCode::ArchiveCreationPlanningFailed,
                RunPhase::ArchiveFinalization,
                take_panic_message(payload),
            ));
            return Ok(());
        }
    };
    match run_checked_creation(&plan, capacity, &mut FinalizationSink::DryRun { evidence }) {
        Ok(()) => Ok(()),
        Err(Escape::Evidence(error)) => Err(error),
        Err(Escape::Work(detail)) => {
            evidence.record_failure(RunFailure::new(
                RunFailureCode::ArchiveCreationPlanningFailed,
                RunPhase::ArchiveFinalization,
                detail,
            ));
            Ok(())
        }
    }
}

/// Plans Archive creation from `preparation`, `choices`, and `rules`: the one
/// planning step shared by Apply and Dry Run.
fn plan_creation(
    preparation: &RunPreparation,
    choices: &ArchiveFinalizationChoices,
    rules: &ArchiveRules,
    cancelled: &dyn Fn() -> bool,
) -> Result<FinalizationPlan, PlanningCancelled> {
    let exclusions = checked_packing_exclusions(preparation);
    plan_finalization(
        preparation.mod_roots(),
        choices,
        rules,
        &exclusions,
        cancelled,
    )
}

/// One line per unplanned Mod Root, naming it and what failed, for the
/// phase-level [`ArchiveFinalizationFailure::PlanningFailed`].
fn unplanned_detail(unplanned: &[UnplannedRoot]) -> String {
    unplanned
        .iter()
        .map(|root| format!("{}: {}", root.root.display(), root.detail))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A Dry Run's warning for each Mod Root `plan` could not plan, as a
/// [`RunDiagnosticCode::ArchiveCreationUnplanned`] at that root.
fn unplanned_warnings(plan: &FinalizationPlan) -> Vec<RunDiagnostic> {
    plan.unplanned
        .iter()
        .map(|root| {
            RunDiagnostic::new(
                RunDiagnosticCode::ArchiveCreationUnplanned,
                RunPhase::ArchiveFinalization,
                root.detail.clone(),
            )
            .with_path(&root.root)
        })
        .collect()
}

/// The warnings `plan` records, Apply and Dry Run alike: one
/// [`RunDiagnosticCode::CaseTwinNames`] per Mod Root holding plugin or
/// Archive names that differ only in case, then one
/// [`RunDiagnosticCode::ArchiveCreationSkipped`] per output left out because
/// nothing would load it, each at its Mod Root and in plan order.
fn plan_warnings(plan: &FinalizationPlan) -> Vec<RunDiagnostic> {
    let case_twins = plan.case_twins.iter().map(|root| {
        RunDiagnostic::new(
            RunDiagnosticCode::CaseTwinNames,
            RunPhase::ArchiveFinalization,
            format!(
                "These names differ only in case: {}. The game, under Windows, Wine or \
                 Proton, sees each group as one name and loads only one of its files. Keep \
                 one file of each group.",
                describe_case_twins(&root.groups)
            ),
        )
        .with_path(&root.mod_root)
    });
    let skipped = plan.unloadable.iter().map(|output| {
        RunDiagnostic::new(
            RunDiagnosticCode::ArchiveCreationSkipped,
            RunPhase::ArchiveFinalization,
            format!(
                "{} was not created: Create Dummy Plugins is off and no plugin loads it, so \
                     packing it and deleting its {} loose files could stop the mod loading \
                     them. The files stay loose. Add {} or turn Create Dummy Plugins on.",
                output.archive_path.display(),
                output.file_count,
                output.plugin_path.display()
            ),
        )
        .with_path(&output.mod_root)
    });
    case_twins.chain(skipped).collect()
}

/// Archive creation's capacity demand over one frozen plan, as
/// [`creation_demand`] computes it for both Apply and Dry Run.
struct CreationDemand {
    /// Everything the phase may write: each Mod Root's Dummy Plugin
    /// allowance plus each planned output's estimate. A volume must fit all
    /// of it before any root mutates.
    phase: Demand,
    /// Only the Dummy Plugin allowances, to which each output attempt's
    /// recheck adds its own output.
    dummies: Demand,
}

/// The capacity demand of Archive creation over `plan`, computed without
/// finalizing it, so an Apply run's Capacity Check and a Dry Run's warning
/// test the same bytes at the same Mod Roots.
///
/// Roots enter the demand in plan order, each with its Dummy Plugin
/// allowance, and each output's `estimated_capacity_bytes` is added to its
/// own root. Planned source deletion is never counted as space.
fn creation_demand(capacity: &CapacityCheck<'_>, plan: &FinalizationPlan) -> CreationDemand {
    let mut phase = capacity.demand();
    let mut dummies = capacity.demand();
    for root in &plan.roots {
        let required = plan.dummy_capacity_by_root[root];
        phase.add(root, required);
        dummies.add(root, required);
    }
    for output in &plan.outputs {
        phase.add(&output.mod_root, output.estimated_capacity_bytes);
    }
    CreationDemand { phase, dummies }
}

/// The Planned Archive Work facts of `plan`'s outputs, in plan order: what
/// each would pack, as planning measured it, and the Dummy Plugin it would
/// need.
fn planned_outputs(plan: &FinalizationPlan) -> Vec<PlannedOutputArchive> {
    plan.outputs
        .iter()
        .map(|output| PlannedOutputArchive {
            archive_path: output.archive_path.clone(),
            mod_root: output.mod_root.clone(),
            kind: output.archive.archive_type(),
            file_count: output.archive.files().len(),
            total_bytes: output.archive.size(),
            dummy_plugin_path: output.plugin_path.clone(),
            deletes_packed_sources: plan.delete_sources,
        })
        .collect()
}

/// The Apply phase's work, which plans the phase and streams each output
/// attempt through `phase`. `account` accumulates in the caller, so an
/// escaping failure or panic keeps every mutation fact established; the
/// caller finishes the phase with it.
#[expect(
    clippy::too_many_arguments,
    reason = "the phase's inputs, plus the handle and account its caller keeps across a panic"
)]
fn run_apply_phase(
    seams: &ArchiveSeams,
    rules: &ArchiveRules,
    capacity: &CapacityCheck<'_>,
    choices: &ArchiveFinalizationChoices,
    preparation: &RunPreparation,
    phase: &mut ArchiveFinalizationHandle<'_, '_>,
    artifacts: &mut TemporaryArtifactRegistry,
    cancelled: &(dyn Fn() -> bool + Sync),
    account: &mut ArchiveFinalizationAccount,
) -> Result<(), Escape> {
    if !preparation
        .policy()
        .requests(RequestedWork::ArchiveCreation)
    {
        // Empty-directory pruning runs under Apply even without Archive
        // creation.
        phase.plan(0).map_err(Escape::Evidence)?;
        prune_empty_directories(preparation.mod_roots(), cancelled, account);
    } else {
        let plan = match plan_creation(preparation, choices, rules, cancelled) {
            Ok(plan) => plan,
            Err(PlanningCancelled) => {
                // Planning made no mutation and has no trustworthy output
                // total to publish.
                account.cancelled = true;
                return Ok(());
            }
        };
        phase.plan(plan.outputs.len()).map_err(Escape::Evidence)?;
        // Planning already logged each output it left out and each root
        // with names that differ only in case; the evidence carries them as
        // warnings, as a Dry Run's does.
        for warning in plan_warnings(&plan) {
            phase.retain_diagnostic(warning);
        }
        run_checked_creation(
            &plan,
            capacity,
            &mut FinalizationSink::Apply {
                seams,
                artifacts,
                cancelled,
                phase,
                account,
            },
        )?;
        // Recorded after the other roots are finalized, and only when the
        // phase found no failure of its own: a shortage, plugin failure or
        // Unexpected Exception says more about the run, and every unplanned
        // root was already logged when planning skipped it.
        if account.failure.is_none() && !plan.unplanned.is_empty() {
            account.fail(OperationFailure::new(
                ArchiveFinalizationFailure::PlanningFailed,
                unplanned_detail(&plan.unplanned),
            ));
        }
    }
    Ok(())
}

/// Where [`run_checked_creation`] records its before-creation Capacity Check
/// verdict and executes or records the frozen plan.
enum FinalizationSink<'s, 'e, 'a> {
    Apply {
        seams: &'s ArchiveSeams,
        artifacts: &'s mut TemporaryArtifactRegistry,
        cancelled: &'s (dyn Fn() -> bool + Sync),
        phase: &'s mut ArchiveFinalizationHandle<'e, 'a>,
        account: &'s mut ArchiveFinalizationAccount,
    },
    DryRun {
        evidence: &'s mut MutableRunEvidence<'a>,
    },
}

impl FinalizationSink<'_, '_, '_> {
    /// Checks for cancellation observed between recording the Apply output
    /// total and running the before-creation Capacity Check.
    fn stopped_before_check(&mut self) -> bool {
        match self {
            Self::Apply {
                cancelled, account, ..
            } => {
                if cancelled() {
                    account.cancelled = true;
                    true
                } else {
                    false
                }
            }
            Self::DryRun { .. } => false,
        }
    }

    /// Logs and records a before-creation capacity warning.
    fn record_capacity_warning(&mut self, warning: RunDiagnostic) {
        match self {
            Self::Apply { phase, .. } => {
                log::warn!("{}: {}", warning.path.display(), warning.detail);
                phase.retain_diagnostic(warning);
            }
            Self::DryRun { evidence } => record_capacity_warning(evidence, warning),
        }
    }

    /// Records a before-creation capacity shortage that stops Archive
    /// creation before any Mod Root mutates.
    fn record_shortage(
        &mut self,
        shortage: CapacityShortage,
        plan: &FinalizationPlan,
    ) -> Result<(), Escape> {
        match self {
            Self::Apply { phase, account, .. } => {
                let archive = plan
                    .outputs
                    .iter()
                    .find(|output| output.mod_root == shortage.root)
                    .map(|output| output.archive_path.as_path());
                record_shortage(shortage, archive, phase, account)
            }
            Self::DryRun { .. } => Ok(()),
        }
    }

    /// Runs the post-check phase work: Apply publishes outputs, maintains
    /// Loading Plugins and prunes; Dry Run records diagnostics, Planned
    /// Archive Work and Application Log lines.
    fn run(
        &mut self,
        plan: &FinalizationPlan,
        capacity: &CapacityCheck<'_>,
        dummy_demand: &Demand,
    ) -> Result<(), Escape> {
        match self {
            Self::Apply {
                seams,
                artifacts,
                cancelled,
                phase,
                account,
            } => execute_apply_plan(
                seams,
                capacity,
                plan,
                dummy_demand,
                artifacts,
                *cancelled,
                phase,
                account,
            ),
            Self::DryRun { evidence } => record_dry_run_plan(plan, evidence),
        }
    }
}

/// Runs the before-creation Capacity Check once over `plan` for both Apply
/// and Dry Run, then dispatches the verdict and post-check work through
/// `sink` with no impossible arms.
fn run_checked_creation(
    plan: &FinalizationPlan,
    capacity: &CapacityCheck<'_>,
    sink: &mut FinalizationSink<'_, '_, '_>,
) -> Result<(), Escape> {
    if sink.stopped_before_check() {
        return Ok(());
    }
    // Each root's volume is frozen the first time the Capacity Check asks
    // for it, for this check and every later recheck, so Several Mods
    // never repeats native volume queries. A panicking query is an
    // unknown volume, not the phase's Unexpected Exception: the
    // unknown-volume rule keeps the check conservative.
    let CreationDemand {
        phase: phase_demand,
        dummies: dummy_demand,
    } = creation_demand(capacity, plan);
    // A Mod Root with no planned writes cannot run out of staging space
    // during this phase, so only roots with demand are checked, in root
    // order.
    match capacity.before_creation(&phase_demand) {
        CreationCapacityVerdict::Fits => {}
        CreationCapacityVerdict::Warn(warning) => sink.record_capacity_warning(warning),
        CreationCapacityVerdict::FailWork(shortage) => {
            return sink.record_shortage(shortage, plan);
        }
    }
    sink.run(plan, capacity, &dummy_demand)
}

/// Records a Dry Run's unplanned roots, plan warnings, output plan basis,
/// planned outputs and "would create" Application Log lines.
fn record_dry_run_plan(
    plan: &FinalizationPlan,
    evidence: &mut MutableRunEvidence<'_>,
) -> Result<(), Escape> {
    // Planning already logged each root it left out; the evidence carries it
    // as a warning, as an Apply run carries it as a contained PlanningFailed.
    for warning in unplanned_warnings(plan) {
        evidence.record_diagnostic(warning);
    }
    // So did each output nothing would load and each root with names that
    // differ only in case; an Apply run records the same warnings.
    for warning in plan_warnings(plan) {
        evidence.record_diagnostic(warning);
    }
    let outputs = planned_outputs(plan);
    evidence
        .record_output_plan_basis(OutputPlanBasis::EstimateFromModRootsAsTheyAre)
        .map_err(Escape::Evidence)?;
    // Outputs that share a fallback Loading Plugin name, such as an Archive
    // and its Textures Archive, would need one Dummy Plugin, so each is
    // reported once.
    for (output, first_plugin) in PlannedOutputArchive::with_first_dummy_plugins(&outputs) {
        // Recorded before it is reported, so the log never names an output
        // the evidence refused.
        evidence
            .record_planned_output(output.clone())
            .map_err(Escape::Evidence)?;
        log::info!(
            "would create {} ({} files, {})",
            output.archive_path.display(),
            output.file_count,
            ByteSize(output.total_bytes)
        );
        if let Some(plugin) = first_plugin {
            log::info!("would create Dummy Plugin {}", plugin.display());
        }
    }
    Ok(())
}

/// Publishes each planned output in one atomic attempt, then maintains
/// Loading Plugins for existing Archives and prunes empty directories.
///
/// Each attempt rechecks capacity first; a known shortage there stops the
/// phase before mutation, with no plugin maintenance or pruning. An unsafe
/// attempt stops later outputs. Plugin maintenance runs per Mod Root after
/// every output, even with no outputs, rechecking only the plugin allowance
/// the remaining roots still need. Pruning waits for all of it and is skipped
/// after cancellation.
#[expect(
    clippy::too_many_arguments,
    reason = "the Apply execution inputs, plus the handle and account its caller keeps across a panic"
)]
fn execute_apply_plan(
    seams: &ArchiveSeams,
    capacity: &CapacityCheck<'_>,
    plan: &FinalizationPlan,
    dummy_demand: &Demand,
    artifacts: &mut TemporaryArtifactRegistry,
    cancelled: &(dyn Fn() -> bool + Sync),
    phase: &mut ArchiveFinalizationHandle<'_, '_>,
    account: &mut ArchiveFinalizationAccount,
) -> Result<(), Escape> {
    for (index, _) in plan.outputs.iter().enumerate() {
        if cancelled() {
            account.cancelled = true;
            break;
        }
        let Some(attempt) = attempt_output(
            plan,
            index,
            artifacts,
            seams,
            capacity,
            dummy_demand,
            &mut account.mutations,
            cancelled,
        ) else {
            // Cancelled inside the write, before anything was published.
            account.cancelled = true;
            break;
        };
        // Only the attempt's own capacity recheck reports this, before
        // any mutation; it ends the phase without plugin work or pruning.
        let capacity_rejected = attempt.outcome.failure_category()
            == Some(ArchiveFinalizationFailure::InsufficientCapacity);
        if !capacity_rejected {
            // The verdict, not the producer's raw claim: partial or unknown
            // mutation stops the phase even when the attempt claims safety.
            // It is taken before the attempt moves into the evidence, so
            // the phase never reads an attempt back.
            account.safe_to_continue = attempt.safe_to_continue();
        }
        // Evidence owns each atomic result before the next output starts.
        phase.record(attempt).map_err(Escape::Evidence)?;
        if capacity_rejected {
            return Ok(());
        }
        if !account.safe_to_continue {
            break;
        }
    }
    account.cancelled = account.cancelled || cancelled();
    if account.cancelled || !account.safe_to_continue {
        return Ok(());
    }

    let cleanup = catch_unwind(AssertUnwindSafe(|| {
        maintain_and_prune(capacity, plan, artifacts, cancelled, phase, account)
    }));
    let detail = match cleanup {
        Ok(Ok(())) => return Ok(()),
        // Run Evidence failures stay distinct from this pass's own.
        Ok(Err(Escape::Evidence(error))) => return Err(Escape::Evidence(error)),
        Ok(Err(Escape::Work(detail))) => detail,
        Err(payload) => take_panic_message(payload),
    };
    account.safe_to_continue = false;
    account.fail(OperationFailure::new(
        ArchiveFinalizationFailure::UnexpectedException,
        detail,
    ));
    Ok(())
}

/// Maintains each Mod Root's Loading Plugins, then prunes every root once
/// all of them finished. Returns early after a recorded plugin failure,
/// shortage or cancellation.
fn maintain_and_prune(
    capacity: &CapacityCheck<'_>,
    plan: &FinalizationPlan,
    artifacts: &mut TemporaryArtifactRegistry,
    cancelled: &dyn Fn() -> bool,
    phase: &mut ArchiveFinalizationHandle<'_, '_>,
    account: &mut ArchiveFinalizationAccount,
) -> Result<(), Escape> {
    for (index, root) in plan.roots.iter().enumerate() {
        if cancelled() {
            account.cancelled = true;
            break;
        }
        if plan.dummy_capacity_by_root[root] != 0 {
            // Earlier roots have already used their plugin allowance, so
            // rechecking it would reject later roots despite a sufficient
            // phase budget.
            let mut remaining = capacity.demand();
            for later in &plan.roots[index..] {
                remaining.add(later, plan.dummy_capacity_by_root[later]);
            }
            if let Some(shortage) = capacity.recheck_at(&remaining, root) {
                return record_shortage(shortage, None, phase, account);
            }
        }
        // A probe may block while cancellation arrives; do not start the
        // next root's plugin mutation after it.
        if cancelled() {
            account.cancelled = true;
            break;
        }
        if !maintain_existing_loading_plugins(plan, root, artifacts, cancelled, account)
            .map_err(Escape::Work)?
        {
            return Ok(());
        }
    }
    // Recoverable attempts keep their source evidence; cancellation keeps
    // every path.
    if !account.cancelled {
        prune_empty_directories(&plan.roots, cancelled, account);
    }
    Ok(())
}

/// Records a known `shortage` at its Mod Root as the attempt of `archive`,
/// or as a phase-level failure when the root has no planned output. The
/// phase stops after it, before any further mutation.
fn record_shortage(
    shortage: CapacityShortage,
    archive: Option<&Path>,
    phase: &mut ArchiveFinalizationHandle<'_, '_>,
    account: &mut ArchiveFinalizationAccount,
) -> Result<(), Escape> {
    let root = shortage.root.clone();
    let failure = OperationFailure::from_capacity_shortage(
        ArchiveFinalizationFailure::InsufficientCapacity,
        shortage,
    );
    match archive {
        None => account.fail(failure),
        Some(archive) => {
            // A known shortage is found before any mutation, so the producer
            // still claims it safe; the phase stops after it regardless.
            let outcome = AttemptOutcome::failed(failure, MutationState::None, true);
            let attempt = ArchiveFinalizationAttempt::new(archive.to_path_buf(), root, outcome);
            phase.record(attempt).map_err(Escape::Evidence)?;
        }
    }
    Ok(())
}

/// How the phase's work stopped short of finishing normally.
enum Escape {
    /// Run Evidence rejected a fact: a producer bug the executor reports
    /// after Safety Cleanup. Never converted into a finalization account,
    /// so the phase is left unfinished.
    Evidence(Error),
    /// The phase's own work failed outside any attempt.
    Work(String),
}

/// [`packing_exclusions`], logging an Application Log error when the
/// Selected Profile has none. Called only where packing is planned, under
/// Apply or Dry Run.
///
/// An empty list here means `FilesToNotPack.txt` was missing or listed no
/// rules: one that exists but cannot be read already refused the run at
/// Preparing, so the message never blames an unreadable file.
fn checked_packing_exclusions(preparation: &RunPreparation) -> Vec<String> {
    let exclusions = packing_exclusions(preparation);
    // The list only filters packing, so its absence matters only when
    // packing runs or is planned.
    if exclusions.is_empty() {
        log::error!(
            "FilesToNotPack.txt is missing or lists no rules, so no Packing Exclusion \
             applies. This can cause a number of issues. For example, for Skyrim, \
             animations will be packed to BSA, preventing them from being detected by FNIS \
             and Nemesis."
        );
    }
    exclusions
}

/// The Selected Profile's Packing Exclusion rules, read from
/// `FilesToNotPack.txt` during Preparing, lowercase with `/` separators.
///
/// **Deviation 16:** each is matched as a case-insensitive substring of the
/// `/`-separated path within the Mod Root, never the absolute path, so a rule
/// cannot match the folder the mods live in.
fn packing_exclusions(preparation: &RunPreparation) -> Vec<String> {
    preparation
        .selected_profile()
        .packing_exclusions()
        .iter()
        .map(|rule| rule.replace('\\', "/").to_lowercase())
        .collect()
}

/// Prunes empty directories beneath each Mod Root, recording one mutation per
/// root that lost any. Cancellation stops before the next root.
fn prune_empty_directories(
    roots: &[PathBuf],
    cancelled: &dyn Fn() -> bool,
    account: &mut ArchiveFinalizationAccount,
) {
    for root in roots {
        if cancelled() {
            account.cancelled = true;
            break;
        }
        let pruned = delete_empty_directories(root);
        if pruned != 0 {
            account.mutations.push(ArchiveFinalizationMutation {
                mod_root: root.clone(),
                path: root.clone(),
                kind: ArchiveFinalizationMutationKind::EmptyDirectoryPruning,
                mutation: MutationState::Committed,
                count: pruned,
            });
        }
    }
}

/// Windows' hidden attribute, which C++'s `QDirIterator` neither listed nor
/// descended into without `QDir::Hidden`.
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;

/// Removes every empty directory beneath `root`, deepest first, and returns
/// how many went (C++ `FilesystemOperations::deleteEmptyDirectories`).
///
/// The root itself is never removed. Reserved staging belongs to Safety
/// Cleanup and is skipped, as are links and other reparse points, which are
/// neither descended into nor removed, and hidden directories, as Qt skipped
/// them. Removal is nonrecursive, so a directory that is not empty, or that
/// cannot be listed, simply stays; an empty one that cannot be removed stays
/// too, with an Application Log warning naming it. **Deviation 20:** C++ also skipped any
/// directory whose full path contained "separator", case-insensitively;
/// that rule is gone.
fn delete_empty_directories(root: &Path) -> usize {
    let mut directories = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            // `DirEntry::metadata` does not follow links on Windows.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_dir()
                || metadata.is_symlink()
                || is_reparse_point(&metadata)
                || metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
            {
                continue;
            }
            let path = entry.path();
            if has_staging_component(path.strip_prefix(root).unwrap_or(&path)) {
                continue;
            }
            directories.push(path.clone());
            pending.push(path);
        }
    }
    // A child's path is always longer than its parent's, so longest first
    // empties each child before its parent is tried, as C++'s length-keyed
    // map iterated from the back did.
    directories.sort_by_key(|path| std::cmp::Reverse(path.as_os_str().encode_wide().count()));
    let mut pruned = 0;
    for directory in &directories {
        match std::fs::remove_dir(directory) {
            Ok(()) => pruned += 1,
            // Most candidates still hold files; trying them is the walk.
            Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            // An empty directory that stays, held open or denied, is the
            // user's to know about: it used to vanish behind `is_ok` (FS-2).
            Err(error) => log::warn!(
                "Could not remove empty directory {}: {error}",
                directory.display()
            ),
        }
    }
    pruned
}
