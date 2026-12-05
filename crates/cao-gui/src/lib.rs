//! Cathedral Assets Optimizer's main window over the composition root.
//!
//! - [`App`] is the window and its behaviour: startup, Profiles, saving and
//!   loading settings, Optimization Run lifecycle, the menu, and modal dialogs.
//! - [`Desktop`] is the seam for native dialogs and shell calls;
//!   [`NativeDesktop`] is the real one.
//! - [`owned_window_attributes`] is the winit hook `main` installs so modal
//!   dialogs are created owned by the main window.
//! - [`bootstrap_log`] installs the Application Log before the window exists,
//!   and [`fail_startup`] reports a startup failure with a critical box and
//!   exit code 1; [`App::attach_log`] shows the log in the Log tab.
//!
//! The `.slint` components themselves are compiled in `cao-gui-ui` and
//! re-exported here as [`ui`].

mod app;
mod desktop;
mod form;
mod log_tab;
mod modal;
mod rules;
mod startup;

pub use app::{App, StartupError};
pub use cao_gui_ui as ui;
pub use desktop::{Desktop, MessageLevel, NativeDesktop};
pub use modal::{depth as modal_depth, owned_window_attributes};
pub use startup::{BootstrapError, app_directory, bootstrap_log, fail_startup};
