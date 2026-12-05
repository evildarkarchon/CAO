//! Pure formatting of Optimization Run presentation labels, progress text, and
//! Run Evidence detail rows.

use std::collections::HashMap;
use std::path::Path;

use cao_archive_rules::ArchiveType;
use cao_core::routing::SkipReason;
use cao_core::run::{
    ByteSize, MutationKind, OptimizationRunResult, OutputPlanBasis, PhaseSkipReason,
    PlannedArchiveWork, PlannedOutputArchive, RunDiagnostic, RunDiagnosticSeverity, RunFailure,
    RunOutcome, RunPhase, RunPhaseRecord, RunPhaseStatus, RunProgress,
};

/// The start of every [`failure_row`].
const FAILURE_PREFIX: &str = "Failure: ";

/// Formats the status label for a [`RunPhaseRecord`], prefixing the
/// cancellation marker when cancellation has already been requested.
pub(super) fn phase_label(record: &RunPhaseRecord, cancelling: bool) -> String {
    let mut label = phase_name(record.phase()).to_owned();
    match record.status() {
        RunPhaseStatus::Executed => {}
        RunPhaseStatus::Skipped => {
            // Matched exhaustively so any new Phase Skip Reason chooses its own label.
            label.push_str(match record.skip_reason() {
                Some(PhaseSkipReason::NoRequestedWork) | None => " - Skipped (No Requested Work)",
            });
        }
        // Only a Dry Run plans Archive work instead of attempting it.
        RunPhaseStatus::Planned => label.push_str(" - Planned (Dry Run)"),
    }
    if cancelling {
        mark_cancelling(&mut label);
    }
    label
}

/// Prefixes a phase label with the cancellation marker, as both an immediate
/// cancellation request and every subsequent Run Phase display it.
pub(super) fn mark_cancelling(label: &mut String) {
    label.insert_str(0, "Cancelling - ");
}

/// The terminal label for each Run Outcome; only success reads as done.
pub(super) fn outcome_label(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Succeeded => "Done",
        RunOutcome::CompletedWithFailures => "Completed With Failures",
        RunOutcome::Cancelled => "Cancelled",
        RunOutcome::Failed => "Failed",
    }
}

/// The progress bar and status bar text: the label plus phase-local attempt
/// counts when determinate Run Progress is present.
pub(super) fn progress_text(label: &str, progress: Option<RunProgress>) -> String {
    match progress {
        Some(progress) => format!(
            "{label} - {} / {} attempts ({} succeeded, {} failed)",
            progress.completed(),
            progress.total(),
            progress.succeeded(),
            progress.failed()
        ),
        None => label.to_owned(),
    }
}

/// The progress bar's fill, from `0.0` to `1.0`. Phases without determinate
/// counts or with zero planned attempts render empty.
pub(super) fn progress_fraction(progress: Option<RunProgress>) -> f32 {
    match progress {
        Some(progress) if progress.total() > 0 => {
            (progress.completed() as f64 / progress.total() as f64) as f32
        }
        _ => 0.0,
    }
}

/// Formats a Run Failure detail row. Streamed rows and terminal copies must
/// produce identical text so terminal assembly deduplicates already-streamed
/// failures.
pub(super) fn failure_row(failure: &RunFailure) -> String {
    format!(
        "{FAILURE_PREFIX}{} | {}",
        failure.detail,
        shown(&failure.path)
    )
}

/// Formats a Run Diagnostic detail row: `Warning:` for warning-level codes
/// (such as a Dry Run Capacity Check shortage) and `Diagnostic:` for
/// informational observations.
pub(super) fn diagnostic_row(diagnostic: &RunDiagnostic) -> String {
    let prefix = match diagnostic.code.severity() {
        RunDiagnosticSeverity::Warning => "Warning",
        RunDiagnosticSeverity::Informational => "Diagnostic",
    };
    format!(
        "{prefix}: {} | {}",
        diagnostic.detail,
        shown(&diagnostic.path)
    )
}

/// Appends the terminal result's Run Evidence to `details`, including
/// Committed Mutations that Safety Cleanup never rolls back. Any Run Failure
/// already streamed as a `Failure:` row is not duplicated.
pub(super) fn append_result_details(details: &mut Vec<String>, result: &OptimizationRunResult) {
    details.push(format!(
        "Cancellation Observed: {}",
        yes_no(result.cancellation_observed())
    ));
    details.push(format!("Final Phase: {}", phase_name(result.final_phase())));
    for root in result.mod_roots() {
        details.push(format!("Mod Root: {}", shown(root)));
    }

    // Multiset: each streamed Failure row absorbs one terminal copy.
    let mut streamed: HashMap<String, usize> = HashMap::new();
    for detail in details
        .iter()
        .filter(|detail| detail.starts_with(FAILURE_PREFIX))
    {
        *streamed.entry(detail.clone()).or_default() += 1;
    }
    for failure in result.failures() {
        let detail = failure_row(failure);
        match streamed.get_mut(&detail) {
            Some(count) if *count > 0 => *count -= 1,
            _ => details.push(detail),
        }
    }

    for failure in result.cleanup_failures() {
        details.push(format!(
            "Cleanup Failure: {} | {}",
            failure.detail,
            shown(&failure.path)
        ));
    }
    for attempt in result.asset_attempts() {
        // The presentable detail comes from the Attempt Outcome's Operation
        // Failure, so a success never adds a row and a failure always does.
        if let Some(failure) = attempt.result.outcome().failure() {
            details.push(format!(
                "Asset Failure: {} | {} | {} | {} | {}",
                shown(attempt.asset.execution_path()),
                attempt.result.operation(),
                failure.detail(),
                shown(attempt.result.affected_path()),
                attempt.result.service_detail()
            ));
        }
    }
    for attempt in result.archive_extraction_attempts() {
        if let Some(failure) = attempt.outcome.failure() {
            details.push(archive_failure_row(&attempt.archive_path, failure.detail()));
        }
    }
    if let Some(finalization) = result.archive_finalization() {
        if let Some(failure) = &finalization.failure {
            details.push(format!("Finalization Failure: {}", failure.detail()));
        }
        for attempt in &finalization.attempts {
            if let Some(failure) = attempt.outcome.failure() {
                details.push(archive_failure_row(&attempt.archive_path, failure.detail()));
            }
        }
    }
    for mutation in result.mutation_summaries() {
        details.push(format!(
            "Committed Mutations Retained: {} | {} | committed={} | partial-or-unknown={}",
            shown(&mutation.mod_root),
            mutation_name(mutation.kind),
            mutation.committed,
            mutation.partial_or_unknown
        ));
    }
    for collision in result.archive_collisions() {
        let mut text = format!(
            "Archive Collision: {} | {} | winner={} | loose-asset-wins={}",
            shown(&collision.mod_root),
            shown(&collision.game_path),
            shown(&collision.winning_archive),
            yes_no(collision.loose_asset_wins)
        );
        for shadowed in &collision.shadowed_archives {
            text.push_str(&format!(" | shadowed={}", shown(shadowed)));
        }
        details.push(text);
    }
    for planned in result.planned_archive_work().extractions() {
        details.push(format!(
            "Planned Extraction: {} | {} | entries={} | winners={} | capacity={} | \
             delete-backups={}",
            shown(&planned.archive_path),
            shown(&planned.mod_root),
            planned.entry_count,
            planned.winner_count,
            ByteSize(planned.estimated_capacity_bytes),
            yes_no(planned.deletes_source_archive)
        ));
    }
    append_planned_creation(details, result.planned_archive_work());
    for (reason, name) in [
        (SkipReason::DisabledAssetKind, "Disabled Asset Kind"),
        (SkipReason::ExcludedAssetVariant, "Excluded Asset Variant"),
    ] {
        let count = result.skipped_asset_count(reason);
        if count != 0 {
            details.push(format!("Skipped Assets: {name} | {count}"));
        }
    }
}

/// The canonical Run Phase vocabulary.
fn phase_name(phase: RunPhase) -> &'static str {
    match phase {
        RunPhase::Preparing => "Preparing",
        RunPhase::DiscoveringArchives => "Discovering Archives",
        RunPhase::ExtractingArchives => "Extracting Archives",
        RunPhase::BuildingEffectiveAssetTree => "Building the Effective Asset Tree",
        RunPhase::ProcessingAssets => "Processing Assets",
        RunPhase::ArchiveFinalization => "Archive Finalization",
        RunPhase::SafetyCleanup => "Safety Cleanup",
    }
}

/// Names a durable effect independently of the Run Phase that ended the run.
fn mutation_name(kind: MutationKind) -> &'static str {
    match kind {
        MutationKind::ArchiveExtraction => "Archive Extraction",
        MutationKind::AssetProcessing => "Asset Processing",
        MutationKind::ArchiveFinalization => "Archive Finalization",
    }
}

/// `yes` or `no`, as detail rows format boolean flags.
fn yes_no(flag: bool) -> &'static str {
    if flag { "yes" } else { "no" }
}

/// Displays a path as detail rows show it.
fn shown(path: &Path) -> std::path::Display<'_> {
    path.display()
}

/// The detail row for an Archive that failed extraction or Archive Finalization.
fn archive_failure_row(archive_path: &Path, detail: &str) -> String {
    format!("Archive Failure: {} | {detail}", shown(archive_path))
}

/// Appends a Dry Run's Planned Archive Work creation rows: each planned output
/// Archive, followed by the Dummy Plugin it would need unless an earlier output
/// already listed it, then the estimate basis note.
fn append_planned_creation(details: &mut Vec<String>, work: &PlannedArchiveWork) {
    for (output, first_plugin) in PlannedOutputArchive::with_first_dummy_plugins(work.outputs()) {
        details.push(format!(
            "Planned Archive: {} | {} | {} | files={} | size={} | delete-sources={}",
            shown(&output.archive_path),
            shown(&output.mod_root),
            packed_kind_name(output.kind),
            output.file_count,
            ByteSize(output.total_bytes),
            yes_no(output.deletes_packed_sources)
        ));
        // Outputs sharing a fallback Loading Plugin name would need one
        // Dummy Plugin between them, so it is listed once.
        if let Some(plugin) = first_plugin {
            details.push(format!("Planned Dummy Plugin: {}", shown(plugin)));
        }
    }
    match work.output_basis() {
        Some(OutputPlanBasis::EstimateFromModRootsAsTheyAre) => details.push(
            "Planned Archive Creation: an estimate from the Mod Roots as they are now; an \
             Apply run plans after Archive extraction and Loose Asset optimization, so its \
             Archives can differ"
                .to_owned(),
        ),
        None => {}
    }
}

/// Names what a planned output Archive would hold.
fn packed_kind_name(kind: ArchiveType) -> &'static str {
    match kind {
        ArchiveType::Standard => "Standard",
        ArchiveType::Incompressible => "Incompressible",
        ArchiveType::Textures => "Textures",
    }
}
