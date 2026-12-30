//! The Optimization Run core of Cathedral Assets Optimizer.
//!
//! Its seams are object-safe traits: the Run Scheduler, Run Configuration
//! Provider and Run Observation Sink, and the Run Toolset's seams (the Asset
//! backend factory producing an Asset Execution Backend, the archive reader
//! and writer, and the volume probe, over which core assembles Asset
//! processing, Archive extraction and Archive Finalization). A filesystem
//! abstraction, a clock and the staging nonce are not seams; tests reach
//! faults through the seams plus real temporary directories.
//!
//! The crate needs no C++ toolchain, logs through the `log` facade (a run that
//! aborts for destroying its own worker also writes that diagnostic straight
//! to stderr, which no log sink would flush in time), and keeps its domain
//! records (`StartError`, `RunFailure`, `AttemptOutcome` with its mutation
//! state, continuation and any `OperationFailure`, `RunOutcome`) as plain
//! data. [`Error`] is the crate's error type for failures crossing a seam.
//!
//! The `test-support` feature adds `test_support`, the fakes of these seams
//! that the run scenarios of this crate, `cao-optimizers` and `cao-gui`
//! share. Enable it only from `[dev-dependencies]`.

pub mod admission;
mod attempt;
mod error;
pub mod execution;
pub mod routing;
pub mod run;
#[cfg(feature = "test-support")]
pub mod test_support;

pub use attempt::{AttemptFacts, AttemptOutcome, CompletedMutation, OperationFailure};
pub use error::Error;
