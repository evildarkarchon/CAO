//! Fakes of `cao-core`'s seams shared by the run scenarios of `cao-core`,
//! `cao-optimizers` and `cao-gui`.
//!
//! Compiled only with the `test-support` feature, which consumers enable
//! from `[dev-dependencies]` alone, so no fake ships in a release build.
//!
//! Each fake here stands in for one seam trait, and fixture trees are real
//! directories the scenarios create themselves.
//!
//! [`ScriptedToolset`] configures a run's Asset backend (defaulting to a
//! no-op backend) and fake Archive seams, and [`ToolsetConfiguration`] returns
//! a fresh Run Toolset over it to each run, so a scenario drives the real Run
//! Executor through its Toolset path. The Toolset is built through the
//! production constructor, so the run does core's real Asset processing,
//! Archive extraction and Archive Finalization over the configured backend,
//! fake reader, writer, volume probe and
//! [`ArchiveRules`](cao_archive_rules::ArchiveRules).
//! [`ToolsetConfiguration::sse`] provides the all-supported [`sse_profile`]
//! most scenarios configure, and [`execute_run`] runs a request through the
//! real Run Executor with the services a scenario supplies.
//!
//! [`ArchiveRunRequest`] builds an Apply request over one Mod Root that
//! requests Archive creation, carrying the run's Archive choices on the Run
//! Request and supplying the profile through its configuration, so a
//! scenario drives Archive extraction and Archive Finalization through a whole
//! Optimization Run. It can also select several Mod Roots, request other work,
//! or give the profile another Archive extension, and executes its run.
//! [`SeamsConfiguration`] builds each run's Toolset over the Archive seams a
//! scenario's builder makes, so `cao-optimizers` can run the same way over
//! its production reader, writer and volume probes.

mod archive_run;
mod archives;
mod backend;
mod configuration;
mod observation;
mod scheduling;
mod toolset;

pub use archive_run::ArchiveRunRequest;
pub use archives::{
    AfterWrite, BeforeSourceRead, ExtractHook, FakeArchiveReader, FakeArchiveWriter, FakeEntry,
    FakeVolumeProbe, FakeWrite, RootProbe, entry, write_archive,
};
pub use backend::{FakeBackend, FakeBackendFactory, FinishedAttempt, LockedStagedFile};
pub use configuration::{
    CallbackConfiguration, FixedConfiguration, Loader, sse_capabilities, sse_profile,
};
pub use observation::{EventLog, ObservationHook, Observed, RecordingSink};
pub use scheduling::{
    CountingInlineScheduler, DeferredScheduler, ExhaustedScheduler, GatedScheduler, WorkerHook,
};
pub use toolset::{
    AssetBackend, AssetFactoryMaker, ProviderLoads, ScriptedToolset, SeamsBuilder,
    SeamsConfiguration, ToolsetConfiguration, execute_run,
};
