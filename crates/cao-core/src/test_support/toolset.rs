//! The scripted Run Toolset, the configuration provider that returns it, and
//! the call that runs a request through the real Run Executor with them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cao_archive_rules::{ArchiveRules, Game};

use crate::Error;
use crate::execution::{
    AssetBackendError, AssetExecutionBackend, AssetExecutionResult, ExecutionTarget,
};
use crate::routing::{AssetOperations, MeshVariant, RoutedAsset, TextureVariant};
use crate::run::{
    ArchiveSeams, AssetBackendFactory, BackendCreation, BackendCreationError, CancellationToken,
    OptimizationRunResult, RunConfigurationProvider, RunExecutor, RunObservationSink, RunRequest,
    RunServices, RunToolset, SelectedProfile, create_run_id,
};
use crate::test_support::{
    FakeArchiveReader, FakeArchiveWriter, FakeBackendFactory, FakeVolumeProbe, sse_profile,
};

/// Makes a fresh [`AssetBackendFactory`] for each Toolset.
pub type AssetFactoryMaker = Box<dyn Fn() -> Box<dyn AssetBackendFactory> + Send + Sync>;

/// How a [`ScriptedToolset`]'s Asset Execution Backend is produced.
#[derive(Default)]
pub enum AssetBackend {
    /// Every Asset runs through a minimal no-op backend that reports no
    /// changes; core's Asset Executor still runs and enforces its own
    /// eligibility and staging rules.
    #[default]
    Noop,
    /// Attempts go through a clone of this fake backend factory, which each
    /// run's Toolset creates its backend from afresh.
    Fake(FakeBackendFactory),
    /// Attempts go through the backend factory this makes afresh for each
    /// run's Toolset.
    Factory(AssetFactoryMaker),
}

/// A Run Toolset configured per scenario, shared between the scenario and the
/// provider that hands a fresh [`RunToolset`] over it to each run.
///
/// Asset attempts run through core's real Asset Executor over the backend
/// selected by `assets`. Archive work is never mocked away: `reader`,
/// `volume_probe` and `writer` are the Toolset's Archive seams,
/// `archive_rules` supplies the game's Archive Rules (defaulting to SSE), and
/// every Toolset is built through the production [`RunToolset::new`] over
/// them. The Archive choices are not part of this configuration, nor of any
/// provider: the run's Archive work takes them from its Run Request, as in
/// production. Every run therefore does core's real Asset processing, Archive
/// extraction and Archive Finalization over the configured backend and fakes,
/// and a scenario observes that work through the run's Run Evidence and, only
/// for what Run Evidence does not hold, the backend's and fakes' own records.
pub struct ScriptedToolset {
    /// How each run's Asset Execution Backend is produced; by default it uses
    /// [`AssetBackend::Noop`].
    pub assets: AssetBackend,
    /// Cancels the run's token as this Asset attempt (counting from 1)
    /// starts, as a user clicking Cancel mid-attempt would; the attempt
    /// itself still runs and completes.
    pub cancel_at_attempt: Option<usize>,
    /// The Archive Rules the run plans Archives with; defaults to SSE.
    pub archive_rules: ArchiveRules,
    pub reader: Arc<FakeArchiveReader>,
    pub volume_probe: Arc<FakeVolumeProbe>,
    /// The Archive writer core's Archive Finalization writes through; keep a
    /// clone to read its writes.
    pub writer: Arc<FakeArchiveWriter>,
    /// Each attempted Asset's execution path, in order.
    pub attempts: Mutex<Vec<PathBuf>>,
}

impl Default for ScriptedToolset {
    fn default() -> Self {
        Self {
            assets: AssetBackend::default(),
            cancel_at_attempt: None,
            archive_rules: ArchiveRules::for_profile(Game::Sse, None),
            reader: Arc::default(),
            volume_probe: Arc::default(),
            writer: Arc::default(),
            attempts: Mutex::default(),
        }
    }
}

impl ScriptedToolset {
    /// Drives Asset attempts through `factory`'s fake backend; keep clones of
    /// its shared logs to observe it.
    pub fn with_backend(self, factory: FakeBackendFactory) -> Self {
        Self {
            assets: AssetBackend::Fake(factory),
            ..self
        }
    }

    /// Drives Asset attempts through a backend factory `make` creates afresh
    /// for each Toolset, for a scenario whose backend the shared fake backend
    /// cannot stand in for.
    pub fn with_backend_factory<F>(self, make: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: AssetBackendFactory + 'static,
    {
        Self {
            assets: AssetBackend::Factory(Box::new(move || Box::new(make()))),
            ..self
        }
    }

    /// Drives Texture, Mesh, and Animation attempts through the real Asset
    /// Executor seam, forwarding each attempt's execution path and
    /// [`ExecutionTarget`] to `hook`.
    ///
    /// Preserves [`Self::attempted`] and [`Self::cancelling_at_attempt`], and
    /// may be reused across multiple runs on the same `ScriptedToolset`.
    pub fn with_asset_hook(
        self,
        hook: impl Fn(&Path, &mut ExecutionTarget<'_>) -> Result<(), AssetBackendError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let hook: Arc<AssetHook> = Arc::new(hook);
        self.with_backend_factory(move || HookAssetBackendFactory(Arc::clone(&hook)))
    }

    /// Cancels the run's token as the `attempt`-th Asset attempt (counting
    /// from 1) starts; see [`ScriptedToolset::cancel_at_attempt`].
    pub fn cancelling_at_attempt(self, attempt: usize) -> Self {
        Self {
            cancel_at_attempt: Some(attempt),
            ..self
        }
    }

    /// A fresh Run Toolset over this script, as a provider returns for one
    /// run, built through the production [`RunToolset::new`] over the fake
    /// Archive seams and `self.archive_rules`. A configured backend factory is
    /// created afresh for each Toolset.
    pub fn toolset(self: &Arc<Self>) -> RunToolset {
        self.toolset_over(self.fake_seams(), self.archive_rules)
    }

    /// The Archive seams over this script's shared fakes: `reader`,
    /// `volume_probe` and `writer`, so every Toolset built over them writes
    /// to the records a scenario reads.
    pub fn fake_seams(&self) -> ArchiveSeams {
        ArchiveSeams {
            reader: self.reader.clone(),
            volume_probe: self.volume_probe.clone(),
            writer: self.writer.clone(),
        }
    }

    /// A fresh Run Toolset whose Asset attempts follow this script and whose
    /// Archive work goes over `seams` and `archive_rules`. It is built
    /// through the production [`RunToolset::new`], as [`Self::toolset`] is.
    pub fn toolset_over(
        self: &Arc<Self>,
        seams: ArchiveSeams,
        archive_rules: ArchiveRules,
    ) -> RunToolset {
        let factory: Box<dyn AssetBackendFactory> = match &self.assets {
            AssetBackend::Noop => Box::new(NoopBackendFactory),
            AssetBackend::Fake(factory) => Box::new(factory.clone()),
            AssetBackend::Factory(make) => make(),
        };
        RunToolset::new(
            Box::new(ObservingBackendFactory {
                script: Arc::clone(self),
                inner: factory,
            }),
            seams,
            archive_rules,
        )
    }

    /// The execution path of every Asset attempt so far, in order.
    pub fn attempted(&self) -> Vec<PathBuf> {
        self.attempts.lock().unwrap().clone()
    }
}

/// Minimal no-op [`AssetExecutionBackend`] backing [`AssetBackend::Noop`].
struct NoopBackend;

impl AssetExecutionBackend for NoopBackend {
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
}

/// Factory creating [`NoopBackend`] for [`AssetBackend::Noop`].
struct NoopBackendFactory;

impl AssetBackendFactory for NoopBackendFactory {
    fn create(
        &mut self,
        _stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        Ok(BackendCreation::Created {
            backend: Box::new(NoopBackend),
            diagnostics: Vec::new(),
        })
    }
}

/// Shared closure backing [`ScriptedToolset::with_asset_hook`].
type AssetHook =
    dyn Fn(&Path, &mut ExecutionTarget<'_>) -> Result<(), AssetBackendError> + Send + Sync;

/// Lightweight [`AssetExecutionBackend`] forwarding Texture, Mesh, and
/// Animation attempts to one caller-supplied hook.
struct HookAssetBackend(Arc<AssetHook>);

impl AssetExecutionBackend for HookAssetBackend {
    fn optimize_texture(
        &mut self,
        path: &Path,
        _variant: TextureVariant,
        _operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        (self.0)(path, target)
    }

    fn optimize_mesh(
        &mut self,
        path: &Path,
        _variant: MeshVariant,
        _operations: AssetOperations,
        _mod_root: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        (self.0)(path, target)
    }

    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        (self.0)(path, target)
    }
}

/// Factory creating [`HookAssetBackend`] for [`ScriptedToolset::with_asset_hook`].
struct HookAssetBackendFactory(Arc<AssetHook>);

impl AssetBackendFactory for HookAssetBackendFactory {
    fn create(
        &mut self,
        _stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        Ok(BackendCreation::Created {
            backend: Box::new(HookAssetBackend(Arc::clone(&self.0))),
            diagnostics: Vec::new(),
        })
    }
}

/// Wraps a configured [`AssetBackendFactory`] to install [`ObservingBackend`]
/// around each created backend while leaving initialization untouched.
struct ObservingBackendFactory {
    script: Arc<ScriptedToolset>,
    inner: Box<dyn AssetBackendFactory>,
}

impl AssetBackendFactory for ObservingBackendFactory {
    fn create(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        match self.inner.create(stop)? {
            BackendCreation::Created {
                backend,
                diagnostics,
            } => Ok(BackendCreation::Created {
                backend: Box::new(ObservingBackend {
                    script: Arc::clone(&self.script),
                    stop: stop.clone(),
                    inner: backend,
                    recorded_current: false,
                }),
                diagnostics,
            }),
            BackendCreation::Cancelled => Ok(BackendCreation::Cancelled),
        }
    }
}

/// Wraps a created [`AssetExecutionBackend`] so [`ScriptedToolset::attempted`]
/// and [`ScriptedToolset::cancelling_at_attempt`] observe every Asset attempt
/// (including early executor rejections that reach only `attempt_finished`)
/// without bypassing core's Asset Executor.
struct ObservingBackend {
    script: Arc<ScriptedToolset>,
    stop: CancellationToken,
    inner: Box<dyn AssetExecutionBackend>,
    recorded_current: bool,
}

impl ObservingBackend {
    fn record_attempt(&mut self, path: &Path) {
        let started = {
            let mut attempts = self.script.attempts.lock().unwrap();
            attempts.push(path.to_path_buf());
            attempts.len()
        };
        if self.script.cancel_at_attempt == Some(started) {
            self.stop.cancel();
        }
    }
}

impl AssetExecutionBackend for ObservingBackend {
    fn optimize_texture(
        &mut self,
        path: &Path,
        variant: TextureVariant,
        operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.recorded_current = true;
        self.record_attempt(path);
        self.inner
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
        self.recorded_current = true;
        self.record_attempt(path);
        self.inner
            .optimize_mesh(path, variant, operations, mod_root, target)
    }

    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        self.recorded_current = true;
        self.record_attempt(path);
        self.inner.optimize_animation(path, target)
    }

    fn attempt_finished(&mut self, asset: &RoutedAsset, result: &AssetExecutionResult) {
        if !std::mem::replace(&mut self.recorded_current, false) {
            self.record_attempt(asset.execution_path());
        }
        self.inner.attempt_finished(asset, result);
    }
}

/// What every load of a scripted provider returns besides its Toolset's
/// Archive seams, and the count of those loads.
///
/// [`ToolsetConfiguration`] and [`SeamsConfiguration`] share it; they differ
/// only in the Archive seams each load's Run Toolset goes over. It carries no
/// Archive choice, as the production provider carries none: the run's
/// Archive work takes them from its Run Request.
pub struct ProviderLoads {
    /// The Selected Profile every load returns.
    pub profile: SelectedProfile,
    /// How many times Preparing has loaded the provider so far.
    pub count: AtomicUsize,
}

impl ProviderLoads {
    /// Loads of `profile`, none made yet.
    fn new(profile: SelectedProfile) -> Self {
        Self {
            profile,
            count: AtomicUsize::new(0),
        }
    }

    /// Counts one load and returns the profile with a fresh mode-agnostic Run
    /// Toolset whose Asset attempts follow `assets` and whose Archive work
    /// goes over `seams`.
    fn load(
        &self,
        assets: &Arc<ScriptedToolset>,
        seams: ArchiveSeams,
        archive_rules: ArchiveRules,
    ) -> Result<(SelectedProfile, RunToolset), Error> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok((
            self.profile.clone(),
            assets.toolset_over(seams, archive_rules),
        ))
    }
}

/// A provider returning one fixed Selected Profile and a fresh Run Toolset
/// over `toolset` for each run. It counts its loads.
///
/// A scenario that scripts nothing passes a default [`ScriptedToolset`].
pub struct ToolsetConfiguration {
    /// The profile and load count of every load.
    pub loads: ProviderLoads,
    /// The configured Asset backend and fake Archive seams every load's
    /// Toolset goes over; keep a clone, or read it here, to observe them.
    pub toolset: Arc<ScriptedToolset>,
}

impl ToolsetConfiguration {
    /// A provider of `profile` and of `toolset`'s Toolsets.
    pub fn new(profile: SelectedProfile, toolset: Arc<ScriptedToolset>) -> Self {
        Self {
            loads: ProviderLoads::new(profile),
            toolset,
        }
    }

    /// A provider of the SSE-like [`sse_profile`] and of `toolset`'s Toolsets.
    pub fn sse(toolset: Arc<ScriptedToolset>) -> Self {
        Self::new(sse_profile(), toolset)
    }
}

/// Executes `request` through the real Run Executor with the services the
/// scenario supplies and a fresh Run ID. Requested work runs only through the
/// Run Toolset `configuration` returns; without a provider, Preparing fails.
pub fn execute_run(
    request: &RunRequest,
    observations: Option<&dyn RunObservationSink>,
    configuration: Option<&dyn RunConfigurationProvider>,
    stop: &CancellationToken,
) -> OptimizationRunResult {
    RunExecutor.execute(
        request,
        RunServices {
            observations,
            configuration,
        },
        stop,
        create_run_id(),
    )
}

impl RunConfigurationProvider for ToolsetConfiguration {
    fn load(&self, _request: &RunRequest) -> Result<(SelectedProfile, RunToolset), Error> {
        self.loads.load(
            &self.toolset,
            self.toolset.fake_seams(),
            self.toolset.archive_rules,
        )
    }
}

/// Builds the Archive seams of one run's Toolset.
pub type SeamsBuilder = Box<dyn Fn() -> ArchiveSeams + Send + Sync>;

/// A provider returning one fixed Selected Profile and, for each run, a
/// fresh Run Toolset over the Archive seams its builder makes and
/// `archive_rules`. It counts its loads.
///
/// Unlike [`ToolsetConfiguration`], its Archive seams are not the typed
/// fakes, so a scenario can drive a run over any reader, writer and volume
/// probe, such as `cao-optimizers`' production adapters with its own probes.
/// The Toolset is built through the production [`RunToolset::new`], so the
/// run does core's real Archive work over the seams, with the choices its
/// Run Request carries. Asset attempts run through `assets`'s configured
/// Asset backend (with its attempt recorder and mid-attempt cancellation);
/// only its Asset backend configuration is used, never its fake Archive seams
/// or Archive Rules.
pub struct SeamsConfiguration {
    /// The profile and load count of every load.
    pub loads: ProviderLoads,
    /// The Archive Rules each run's Toolset plans with; defaults to SSE.
    pub archive_rules: ArchiveRules,
    /// Called once per run, as Preparing loads the configuration, so each
    /// run's Toolset has seams of its own.
    pub seams: SeamsBuilder,
    /// The Asset backend configuration and attempt recorder; keep a clone to
    /// read its attempts.
    pub assets: Arc<ScriptedToolset>,
}

impl SeamsConfiguration {
    /// A provider of `profile`, default SSE [`ArchiveRules`], and Toolsets
    /// over the seams `seams` builds. Asset attempts run through
    /// [`AssetBackend::Noop`] by default.
    pub fn new(profile: SelectedProfile, seams: SeamsBuilder) -> Self {
        Self {
            loads: ProviderLoads::new(profile),
            archive_rules: ArchiveRules::for_profile(Game::Sse, None),
            seams,
            assets: Arc::new(ScriptedToolset::default()),
        }
    }

    /// Replaces the Archive Rules each run's Toolset plans with.
    pub fn with_archive_rules(self, archive_rules: ArchiveRules) -> Self {
        Self {
            archive_rules,
            ..self
        }
    }

    /// Configures each run's Asset backend and attempt observation with
    /// `assets`; see [`SeamsConfiguration::assets`].
    pub fn with_assets(self, assets: Arc<ScriptedToolset>) -> Self {
        Self { assets, ..self }
    }
}

impl RunConfigurationProvider for SeamsConfiguration {
    fn load(&self, _request: &RunRequest) -> Result<(SelectedProfile, RunToolset), Error> {
        self.loads
            .load(&self.assets, (self.seams)(), self.archive_rules)
    }
}
