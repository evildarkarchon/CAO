//! The fake Asset Execution Backend.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cao_winfs::{Access, Open, Share};

use crate::execution::{
    AssetBackendError, AssetExecutionBackend, AssetExecutionResult, ExecutionTarget, LoadFailure,
};
use crate::routing::{
    AssetOperation, AssetOperations, ExecutionMode, MeshVariant, RoutedAsset, TextureVariant,
};
use crate::run::{
    AssetBackendFactory, BackendCreation, BackendCreationError, CancellationToken, RunDiagnostic,
};

/// How the fake backend treats one Asset, chosen by a marker in its file name.
///
/// `unloadable` fails to load as undecodable content (which Apply
/// quarantines), `unreadable` fails to load as a file that cannot be read
/// (which it does not), `panics` panics while optimizing, `changes` reports a
/// change to persist; anything else is evaluated as unchanged. In Apply a
/// change is saved as `optimized <name>` (an Animation's output as
/// `converted <name>`), unless the name also contains `unsaveable`.
///
/// Each attempt-finished notification goes to `finished`, apart from `calls`.
pub struct FakeBackend {
    pub calls: Arc<Mutex<Vec<String>>>,
    pub finished: Arc<Mutex<Vec<FinishedAttempt>>>,
}

/// One attempt-finished notification the fake backend received.
#[derive(Debug, Clone)]
pub struct FinishedAttempt {
    pub asset: RoutedAsset,
    /// The result the backend was told the attempt finished with.
    pub result: AssetExecutionResult,
    /// Whether the Asset's execution path still existed when the backend was
    /// notified; Quarantine renames a failed load away.
    pub source_present: bool,
}

impl FakeBackend {
    /// A backend appending each call, as `<call> <file name>`, to `calls`.
    pub fn new(calls: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            calls,
            finished: Arc::default(),
        }
    }

    fn record(&self, call: &str, path: &Path) {
        let name = path.file_name().unwrap().to_string_lossy();
        self.calls.lock().unwrap().push(format!("{call} {name}"));
    }

    fn name_of(path: &Path) -> String {
        path.file_name().unwrap().to_string_lossy().into_owned()
    }

    /// Fails load when `path` carries an `unloadable` or `unreadable` marker.
    fn check_load(path: &Path) -> Result<(), AssetBackendError> {
        let path_str = path.to_string_lossy();
        if path_str.contains("unloadable") {
            Err(AssetBackendError::Load(LoadFailure::Undecodable(format!(
                "cannot decode {path_str}"
            ))))
        } else if path_str.contains("unreadable") {
            Err(AssetBackendError::Load(LoadFailure::Unreadable(format!(
                "cannot read {path_str}"
            ))))
        } else {
            Ok(())
        }
    }

    /// Evaluates `path`'s markers (`panics`, `changes`), returning whether the
    /// Asset would change.
    fn evaluate(path: &Path) -> bool {
        let name = Self::name_of(path);
        if name.contains("panics") {
            panic!("the backend panicked while optimizing {name}");
        }
        name.contains("changes")
    }

    /// Formats `<prefix> <name>` for Apply persistence, or fails when the
    /// Asset's name contains `unsaveable`.
    fn save_payload(path: &Path, prefix: &str) -> Result<String, AssetBackendError> {
        let name = Self::name_of(path);
        if name.contains("unsaveable") {
            return Err(AssetBackendError::Save(format!("cannot save {name}")));
        }
        Ok(format!("{prefix} {name}"))
    }

    /// Writes `<prefix> <name>` through [`ExecutionTarget::write_staged`] in
    /// Apply, unless the Asset's name contains `unsaveable`.
    fn save_staged(
        path: &Path,
        prefix: &str,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        if target.mode() == ExecutionMode::DryRun {
            return Ok(());
        }
        let payload = Self::save_payload(path, prefix)?;
        target.write_staged(payload.as_bytes())
    }

    /// Stages and writes `<prefix> <name>` through [`ExecutionTarget::stage`]
    /// for Animations, unless the Asset's name contains `unsaveable`.
    fn save_via_stage(
        path: &Path,
        prefix: &str,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        let Some(staged) = target.stage()? else {
            return Ok(());
        };
        let payload = Self::save_payload(path, prefix)?;
        std::fs::write(staged, payload).unwrap();
        Ok(())
    }
}

/// The backend factory of the fake backend, scripted per scenario.
///
/// Every handle is shared, so a scenario can keep a clone after handing the
/// factory to [`RunToolset`](crate::run::RunToolset).
#[derive(Clone, Default)]
pub struct FakeBackendFactory {
    /// The call log every created backend appends to.
    pub calls: Arc<Mutex<Vec<String>>>,
    /// The attempt-finished log every created backend appends to.
    pub finished: Arc<Mutex<Vec<FinishedAttempt>>>,
    /// How many times `create` was called.
    pub creations: Arc<AtomicUsize>,
    /// The Run Diagnostics creation returns to retain, whether it succeeds or
    /// fails with `failure`.
    pub diagnostics: Vec<RunDiagnostic>,
    /// When set, `create` fails with this message instead of creating a
    /// backend, still carrying `diagnostics`.
    pub failure: Option<String>,
}

impl AssetBackendFactory for FakeBackendFactory {
    /// Creates a [`FakeBackend`] over the shared logs, unless `failure` is
    /// scripted. A cancelled `stop` is observed as the production factory's
    /// Headpart Mesh scan observes it: as cancelled initialization.
    fn create(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        self.creations.fetch_add(1, Ordering::SeqCst);
        if stop.is_cancelled() {
            return Ok(BackendCreation::Cancelled);
        }
        if let Some(failure) = &self.failure {
            return Err(BackendCreationError::new(failure.clone())
                .with_diagnostics(self.diagnostics.clone()));
        }
        Ok(BackendCreation::Created {
            backend: Box::new(FakeBackend {
                finished: Arc::clone(&self.finished),
                ..FakeBackend::new(Arc::clone(&self.calls))
            }),
            diagnostics: self.diagnostics.clone(),
        })
    }
}

impl AssetExecutionBackend for FakeBackend {
    fn optimize_texture(
        &mut self,
        path: &Path,
        _variant: TextureVariant,
        _operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.record("optimize_texture", path);
        Self::check_load(path)?;
        if Self::evaluate(path) {
            Self::save_staged(path, "optimized", target)?;
        }
        Ok(())
    }

    fn optimize_mesh(
        &mut self,
        path: &Path,
        _variant: MeshVariant,
        operations: AssetOperations,
        _mod_root: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.record("optimize_mesh", path);
        Self::check_load(path)?;
        if operations.contains(AssetOperation::Optimization) && Self::evaluate(path) {
            Self::save_staged(path, "optimized", target)?;
        }
        Ok(())
    }

    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.record("optimize_animation", path);
        if Self::evaluate(path) {
            Self::save_via_stage(path, "converted", target)?;
        }
        Ok(())
    }

    fn attempt_finished(&mut self, asset: &RoutedAsset, result: &AssetExecutionResult) {
        self.finished.lock().unwrap().push(FinishedAttempt {
            asset: asset.clone(),
            result: result.clone(),
            source_present: asset.execution_path().exists(),
        });
    }
}

/// A staged sibling file held open to deny deletion (or all access), so core's
/// abandonment and Safety Cleanup leave it registered under Temporary Ownership
/// until this guard is dropped.
#[must_use = "dropping LockedStagedFile releases the lock"]
pub struct LockedStagedFile {
    path: PathBuf,
    _handle: File,
}

impl LockedStagedFile {
    /// Stages a writable sibling through `target`, copies `source`'s exact
    /// bytes into it, and holds it open with `FILE_SHARE_READ` (denying write
    /// and delete sharing).
    ///
    /// Core's idempotency check can still read the staged bytes and finish
    /// cleanly with no mutation, while abandonment and Safety Cleanup cannot
    /// delete the staged file until this guard is dropped.
    ///
    /// # Errors
    /// Propagates [`AssetBackendError::StagingAborted`] if staging aborts.
    ///
    /// # Panics
    /// When called outside Apply mode (where `target.stage()` returns `None`)
    /// or when copying/opening the staged file fails.
    pub fn stage_identical(
        source: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<Self, AssetBackendError> {
        let staged = target
            .stage()?
            .expect("Apply stages a writable sibling")
            .to_path_buf();
        std::fs::copy(source, &staged).unwrap();
        let handle = Open::new(Access::READ, Share::READ)
            .open(&staged)
            .expect("holds the staged sibling open without delete sharing");
        Ok(Self {
            path: staged,
            _handle: handle,
        })
    }

    /// Stages a writable sibling through `target`, writes temporary bytes into
    /// it, and holds it open exclusively (`Share::NONE`), so neither
    /// abandonment nor Safety Cleanup can read or delete it until this guard
    /// is dropped.
    ///
    /// # Errors
    /// Propagates [`AssetBackendError::StagingAborted`] if staging aborts.
    ///
    /// # Panics
    /// When called outside Apply mode (where `target.stage()` returns `None`)
    /// or when writing/opening the staged file fails.
    pub fn stage_dirty(target: &mut ExecutionTarget<'_>) -> Result<Self, AssetBackendError> {
        let staged = target
            .stage()?
            .expect("Apply stages a writable sibling")
            .to_path_buf();
        std::fs::write(&staged, b"temporary").unwrap();
        let handle = Open::new(Access::READ, Share::NONE)
            .open(&staged)
            .expect("holds the staged sibling open exclusively");
        Ok(Self {
            path: staged,
            _handle: handle,
        })
    }

    /// The path of the locked staged sibling.
    pub fn path(&self) -> &Path {
        &self.path
    }
}
