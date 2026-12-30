//! Cathedral Assets Optimizer's main window over the composition root.
//!
//! - [`App`] is the window and its behaviour: startup, Profiles, saving and
//!   loading settings, Optimization Run lifecycle, the menu, and modal dialogs.
//! - [`ApplicationLog`] and [`LogError`] are the Application Log owned by
//!   `cao-gui` (ADR-0005): the rolling HTML sink installed by [`bootstrap_log`]
//!   and mirrored in the Log tab through [`App::attach_log`].
//! - [`Desktop`] is the seam for native dialogs and shell calls;
//!   [`NativeDesktop`] is the real one.
//! - [`owned_window_attributes`] is the winit hook `main` installs so modal
//!   dialogs are created owned by the main window.
//! - [`fail_startup`] reports a startup failure with a critical box and exit
//!   code 1.
//!
//! The `.slint` components themselves are compiled in `cao-gui-ui` and
//! re-exported here as [`ui`].

mod app;
mod application_log;
mod desktop;
mod log_tab;
mod modal;
mod startup;

pub use app::{App, StartupError};
pub use application_log::{ApplicationLog, LogError};
pub use cao_gui_ui as ui;
pub use desktop::{Desktop, MessageLevel, NativeDesktop};
pub use modal::{depth as modal_depth, owned_window_attributes};
pub use startup::{BootstrapError, app_directory, bootstrap_log, fail_startup};
