//! The Cathedral Assets Optimizer executable: locates the install directory,
//! sets up Slint and the Application Log, and opens the main window.

// A GUI executable opens no console window.
#![windows_subsystem = "windows"]

use std::process::ExitCode;
use std::rc::Rc;

use anyhow::Context;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        // There is no window, or it failed; a standalone box is all that is
        // left, and it blocks so the exit waits for the user (exit code 1).
        Err(error) => cao_gui::fail_startup(&error, |title, text| {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title(title)
                .set_description(text)
                .set_buttons(rfd::MessageButtons::Ok)
                .show();
        }),
    }
}

/// Sets up the platform and the Application Log, then runs the window until it
/// closes.
fn run() -> anyhow::Result<()> {
    // Before any window exists: the winit backend reads it at window creation.
    cao_gui_unsafe::use_slint_drawn_menu_bar();
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("femtovg".into())
        .with_winit_window_attributes_hook(cao_gui::owned_window_attributes)
        .select()
        .context("the winit/femtovg backend could not be started")?;

    // The app directory is derived from the executable path, never the working
    // directory, and passed explicitly to every subsystem.
    let app_dir = cao_gui::app_directory().context("the exe's directory could not be found")?;
    // Install the Application Log before the window exists so the Log tab
    // replays startup records from the beginning of the session.
    let log =
        cao_gui::bootstrap_log(&app_dir).context("the Application Log could not be started")?;
    let service = cao_optimizers::run_service(&app_dir);
    let app = cao_gui::App::new(
        &app_dir,
        Rc::new(cao_gui::NativeDesktop),
        service,
        Some(log),
    )?;
    app.run()?;
    Ok(())
}
