//! The main window's behaviour: startup, Profile selection and creation, saving
//! and loading settings, and the menu. Profile state, form synchronization, and
//! rule display are owned by [`profile_form`]; Optimization Runs are
//! coordinated by [`run_controller`].

mod input;
mod profile_form;
mod run_controller;

use std::cell::{OnceCell, RefCell};
use std::path::Path;
use std::rc::{Rc, Weak};

use cao_core::run::OptimizationRunService;
use cao_gui_ui::{
    AboutSlintDialog, ChoiceDialog, FormatItem, FormatsDialog, MainWindow, TextInputDialog,
};
use cao_optimizers::application_log::ApplicationLog;
use cao_profiles::{ClosedSet, OptimizationMode, ProfileError, UnwantedFormat};
use slint::{
    CloseRequestResponse, ComponentHandle, FilterModel, Model, ModelRc, SharedString, VecModel,
};

use self::profile_form::{ProfileForm, SaveScope};
use crate::desktop::{Desktop, MessageLevel};
use crate::log_tab::AttachedLog;
use crate::modal::ModalSlot;

const DOCUMENTATION_URL: &str = "https://www.nexusmods.com/skyrimspecialedition/mods/23316";
const DISCORD_URL: &str = "https://discordapp.com/invite/B9abN8d";

/// Why the window could not start.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    /// `profiles/` holds no profile, so there is nothing to select. Usually the
    /// exe was moved away from its `profiles/` directory.
    #[error("no profiles were found in `{}`", path.display())]
    NoProfiles { path: std::path::PathBuf },
    /// `profiles/common.ini` exists but cannot be read.
    #[error(transparent)]
    Profile(#[from] ProfileError),
    /// Slint could not create the window.
    #[error("the window could not be created: {0}")]
    Window(#[from] slint::PlatformError),
}

/// The main window and its state. Create it with [`App::new`]; every callback
/// holds it weakly, so dropping the last `Rc` drops the window too.
pub struct App {
    /// This app's own `Rc`, weakly, for the callbacks it hands out.
    me: Weak<Self>,
    window: MainWindow,
    desktop: Rc<dyn Desktop>,
    /// Profile catalog, tab model, loaded form state, settings-tab sync, and
    /// rule display.
    profile_form: ProfileForm,
    /// Optimization Run lifecycle, event dispatch, and presentation sync.
    runs: run_controller::RunController,
    name_dialog: ModalSlot<TextInputDialog>,
    base_dialog: ModalSlot<ChoiceDialog>,
    about_slint_dialog: ModalSlot<AboutSlintDialog>,
    formats_dialog: ModalSlot<FormatsDialog>,
    /// The Application Log, once `main` has attached it (#511).
    log: OnceCell<AttachedLog>,
    /// Whether the current folder drop's first path has been handled (#512).
    drop_handled: std::cell::Cell<bool>,
}

impl App {
    /// Creates the main window over the CAO install in `app_dir`, using
    /// `service` for Optimization Runs. The window is not shown yet.
    ///
    /// Loads `common.ini`, selects its Profile (or SSE when that Profile is
    /// missing), shows the Profile's settings and, on the very first start, a
    /// welcome message.
    ///
    /// # Errors
    /// [`StartupError`] when `profiles/` has no profile, `common.ini` cannot be
    /// read, or the window cannot be created.
    pub fn new(
        app_dir: &Path,
        desktop: Rc<dyn Desktop>,
        service: OptimizationRunService,
    ) -> Result<Rc<Self>, StartupError> {
        let profile_form = ProfileForm::open(app_dir)?;
        let window = MainWindow::new()?;
        let app = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            window,
            desktop,
            profile_form,
            runs: run_controller::RunController::new(service),
            name_dialog: ModalSlot::default(),
            base_dialog: ModalSlot::default(),
            about_slint_dialog: ModalSlot::default(),
            formats_dialog: ModalSlot::default(),
            log: OnceCell::new(),
            drop_handled: Default::default(),
        });

        app.wire();
        for message in app.profile_form.initialize(&app.window) {
            app.error("Profile", &message);
        }
        app.first_start();
        Ok(app)
    }

    /// Shows the window and runs the event loop until it closes.
    ///
    /// # Errors
    /// The `PlatformError` from showing the window or running the loop.
    pub fn run(&self) -> Result<(), slint::PlatformError> {
        self.window.run()
    }

    /// The main window component.
    pub fn window(&self) -> &MainWindow {
        &self.window
    }

    /// The open "New profile" name dialog, if any.
    pub fn name_dialog(&self) -> Option<TextInputDialog> {
        self.name_dialog.dialog()
    }

    /// The open "Base profile" dialog, if any.
    pub fn base_dialog(&self) -> Option<ChoiceDialog> {
        self.base_dialog.dialog()
    }

    /// The open About Slint dialog, if any.
    pub fn about_slint_dialog(&self) -> Option<AboutSlintDialog> {
        self.about_slint_dialog.dialog()
    }

    /// The open unwanted-formats dialog, if any.
    pub fn formats_dialog(&self) -> Option<FormatsDialog> {
        self.formats_dialog.dialog()
    }

    /// Connects the window's callbacks. Each holds the app weakly: the window
    /// owns its callbacks, and the app owns the window.
    fn wire(&self) {
        let ui = &self.window;
        let app = &self.me;
        let with = |action: fn(&Self)| self.with(action);
        ui.on_profile_selected(self.with_arg(Self::profile_selected));
        ui.on_new_profile(with(Self::new_profile));
        ui.on_open_directory(with(Self::open_directory));
        ui.on_advanced_clicked(self.with_arg(|app, _: bool| {
            app.tutorial(
                "Advanced settings",
                "Advanced settings can only be modified when using custom profiles.",
                Box::new(|| {}),
            );
        }));
        // Persist the updated debug-log preference before applying it.
        ui.on_debug_log_toggled(self.with_arg(|app, debug| {
            app.save();
            app.debug_log_toggled(debug);
        }));
        ui.on_open_log(with(Self::open_log));
        ui.on_open_docs(with(|app| app.desktop.open(DOCUMENTATION_URL)));
        ui.on_open_discord(with(|app| app.desktop.open(DISCORD_URL)));
        ui.on_about(with(Self::about));
        ui.on_about_slint(with(Self::about_slint));
        ui.on_run_clicked(with(Self::run_clicked));
        ui.on_edit_unwanted(with(Self::edit_unwanted));
        self.wire_rules();
        ui.on_step_tab(self.with_arg(|app, delta| app.profile_form.step_tab(&app.window, delta)));
        ui.window().on_close_requested({
            let app = app.clone();
            move || {
                if let Some(app) = app.upgrade() {
                    // During a run the window stays open: the run is cancelled,
                    // and the window closes once it reports its outcome (#510).
                    if app.may_close() {
                        // Hides the window itself, unless a save failed and
                        // the user keeps it open (GUI-4).
                        app.close_window();
                    }
                    return CloseRequestResponse::KeepWindowShown;
                }
                // Fails only without an event loop (headless), where hiding the
                // window is all closing means.
                let _ = slint::quit_event_loop();
                CloseRequestResponse::HideWindow
            }
        });
        self.wire_tabs_and_drop();
    }

    // ---- Profiles

    /// Selects the Profile chosen in the Profile combo.
    fn profile_selected(&self, index: i32) {
        if let Some(name) = self.profile_form.profile_name(index) {
            self.select_profile(&name);
        }
    }

    /// Saves the window into the current Profile, loads `name` into it, and
    /// stamps a new Application Log for it.
    fn select_profile(&self, name: &str) {
        self.save();
        self.load_profile(name);
        self.stamp_log(name);
    }

    /// Loads Profile `name` into the window and reports any load errors.
    fn load_profile(&self, name: &str) {
        for message in self.profile_form.load_profile(&self.window, name) {
            self.error("Profile", &message);
        }
    }

    /// Which files saving should write right now: only `common.ini` while an
    /// Optimization Run is active (so locked Profile files stay untouched until
    /// it finishes), and all files otherwise.
    fn save_scope(&self) -> SaveScope {
        if self.runs.is_active() {
            SaveScope::CommonOnly
        } else {
            SaveScope::All
        }
    }

    /// Saves the common settings, then, unless an Optimization Run is active,
    /// the options into `settings.ini` and the settings into `profile.ini` of
    /// the current Profile. Failures are shown and logged, not raised.
    ///
    /// Returns `false` when the window's settings could not be written to
    /// `profile.ini`, which then differs from what the window shows. The other
    /// failures are only shown: a run reads its settings from `profile.ini` but
    /// takes its options from memory.
    pub fn save(&self) -> bool {
        let failures = self.profile_form.save(&self.window, self.save_scope());
        for message in &failures.messages {
            self.error("Save", message);
        }
        !failures.profile_ini_failed
    }

    /// Saves the window and closes it, once no run holds it open.
    ///
    /// When something could not be saved, the window stays open and asks
    /// whether to close anyway or keep it open, naming what failed (GUI-4):
    /// closing in the same turn would drop the session's settings with no
    /// trace, because an error box is asynchronous and the event loop would end
    /// before it shows. Each failure is logged either way. Keeping it open
    /// leaves the window usable and, after a run whose end the close waited
    /// for, unlocks its controls.
    fn close_window(&self) {
        let failures = self.profile_form.save(&self.window, self.save_scope());
        if failures.messages.is_empty() {
            self.quit();
            return;
        }
        for message in &failures.messages {
            log::error!("Save: {message}");
        }
        let text = format!(
            "{}\n\nClosing now loses what could not be saved.",
            failures.messages.join("\n")
        );
        let app = self.weak();
        self.desktop.ask(
            self.window.window(),
            MessageLevel::Warning,
            "Close",
            &text,
            "Close anyway",
            "Keep open",
            Box::new(move |close| {
                let Some(app) = app.upgrade() else { return };
                if close {
                    app.quit();
                } else {
                    app.close_declined();
                }
            }),
        );
    }

    /// Hides the window and ends the event loop, which ends [`App::run`].
    fn quit(&self) {
        // Both fail only without a real window or event loop (headless),
        // where hiding and quitting have nothing more to do.
        let _ = self.window.hide();
        let _ = slint::quit_event_loop();
    }

    /// Shows the New profile tutorial, then prompts for a name and base
    /// Profile before creating and selecting it.
    fn new_profile(&self) {
        let app = self.weak();
        self.tutorial(
            "New profile",
            "You are about to create a new profile. It will create a new directory in 'CAO/profiles'. Please check it out after creation, some files will be created inside it.",
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.ask_profile_name();
                }
            }),
        );
    }

    /// Opens the "New profile" name dialog.
    fn ask_profile_name(&self) {
        let app = self.weak();
        let opened = self.name_dialog.open(&self.window, || {
            let dialog = TextInputDialog::new()?;
            dialog.set_dialog_title("New profile".into());
            dialog.set_label("Name:".into());
            let confirm = (app.clone(), dialog.as_weak());
            dialog.on_confirm(move || {
                let (Some(app), Some(dialog)) = (confirm.0.upgrade(), confirm.1.upgrade()) else {
                    return;
                };
                let name = dialog.get_value().to_string();
                // Treat an empty name as cancelling the dialog.
                if name.is_empty() {
                    app.name_dialog.close();
                    return;
                }
                // Refused in place, before the base is asked for: the dialog
                // stays open with the reason, so the name can be corrected.
                if let Err(error) = app.profile_form.check_new_name(&name) {
                    dialog.set_error(error.to_string().into());
                    return;
                }
                app.name_dialog.close();
                app.ask_base_profile(name);
            });
            let dismiss = app.clone();
            dialog.on_dismiss(move || {
                if let Some(app) = dismiss.upgrade() {
                    app.name_dialog.close();
                }
            });
            Ok(dialog)
        });
        self.report_dialog_error(opened);
    }

    /// Opens the "Base profile" dialog for the new Profile `name`.
    fn ask_base_profile(&self, name: String) {
        let app = self.weak();
        let opened = self.base_dialog.open(&self.window, || {
            let dialog = ChoiceDialog::new()?;
            dialog.set_dialog_title("Base profile".into());
            dialog.set_label("Which profile do you want to use as a base?".into());
            dialog.set_choices(self.profile_form.profile_names());
            dialog.set_current_index(self.window.get_profile_index());
            let confirm = (app.clone(), dialog.as_weak());
            dialog.on_confirm(move || {
                let (Some(app), Some(dialog)) = (confirm.0.upgrade(), confirm.1.upgrade()) else {
                    return;
                };
                let base = app
                    .profile_form
                    .profile_name(dialog.get_current_index())
                    .unwrap_or_default();
                app.base_dialog.close();
                app.create_profile(&name, &base);
            });
            let dismiss = app.clone();
            dialog.on_dismiss(move || {
                if let Some(app) = dismiss.upgrade() {
                    app.base_dialog.close();
                }
            });
            Ok(dialog)
        });
        self.report_dialog_error(opened);
    }

    /// Creates Profile `name` from `base`, refreshes the Profile list, and
    /// selects the new Profile.
    fn create_profile(&self, name: &str, base: &str) {
        if let Err(error) = self.profile_form.create_profile(name, base) {
            self.error(
                "New profile",
                &format!("The profile could not be created: {error}"),
            );
            return;
        }
        self.select_profile(name);
    }

    // ---- Top row and menu

    /// "Open Directory": asks for the mod folder.
    fn open_directory(&self) {
        let current = self.window.get_user_path().to_string();
        let window = self.window.as_weak();
        self.desktop.pick_folder(
            self.window.window(),
            Some(Path::new(&current)),
            Box::new(move |folder| {
                if let (Some(folder), Some(window)) = (folder, window.upgrade()) {
                    window.set_user_path(folder.display().to_string().into());
                }
            }),
        );
    }

    /// Help → About.
    fn about(&self) {
        let text = format!(
            "Cathedral Assets Optimizer {}\nMade by G'k\nThis program is distributed in the hope that it will be useful but WITHOUT ANY WARRANTLY. See the Mozilla Public License",
            env!("CARGO_PKG_VERSION")
        );
        self.desktop.message(
            Some(self.window.window()),
            MessageLevel::Info,
            "About",
            &text,
            Box::new(|| {}),
        );
    }

    /// Help → About Slint.
    fn about_slint(&self) {
        let app = self.weak();
        let opened = self.about_slint_dialog.open(&self.window, || {
            let dialog = AboutSlintDialog::new()?;
            dialog.on_confirm(move || {
                if let Some(app) = app.upgrade() {
                    app.about_slint_dialog.close();
                }
            });
            Ok(dialog)
        });
        self.report_dialog_error(opened);
    }

    /// Shows a standalone welcome box the first time CAO runs and records it
    /// in `common.ini`.
    fn first_start(&self) {
        let Some(saved) = self.profile_form.consume_first_start() else {
            return;
        };
        if let Err(error) = saved {
            self.error(
                "Save",
                &format!("The common settings could not be saved: {error}"),
            );
        }
        self.desktop.message(
            None,
            MessageLevel::Info,
            &format!("Welcome to Cathedral Assets Optimizer {}", env!("CARGO_PKG_VERSION")),
            "It appears you are running CAO for the first time. All options have tooltips explaining what they do. If you need help, you can also join us on Discord. A dark theme is also available.",
            Box::new(|| {}),
        );
    }

    // ---- Helpers

    /// A weak handle to this app, for callbacks.
    fn weak(&self) -> Weak<Self> {
        self.me.clone()
    }

    /// A no-argument window callback that runs `action` on the app, holding it
    /// weakly (the window owns its callbacks, and the app owns the window). It
    /// does nothing once the app is gone.
    fn with(&self, action: impl Fn(&Self) + 'static) -> impl Fn() + 'static {
        let app = self.weak();
        move || {
            if let Some(app) = app.upgrade() {
                action(&app);
            }
        }
    }

    /// [`App::with`] for a callback that passes one argument on to `action`.
    fn with_arg<A>(&self, action: impl Fn(&Self, A) + 'static) -> impl Fn(A) + 'static {
        let app = self.weak();
        move |argument| {
            if let Some(app) = app.upgrade() {
                action(&app, argument);
            }
        }
    }

    /// Shows a tutorial information box when Tools → Show tutorials is on;
    /// runs `then` after it closes, or immediately when tutorials are off.
    fn tutorial(&self, title: &str, text: &str, then: Box<dyn FnOnce()>) {
        if self.window.get_show_tutorials() {
            self.desktop.message(
                Some(self.window.window()),
                MessageLevel::Info,
                title,
                text,
                then,
            );
        } else {
            then();
        }
    }

    /// A critical box over the window, also written to the Application Log:
    /// the box is asynchronous, so a window closing in the same turn would
    /// lose it, and the log keeps what the user may not have read (GUI-4).
    fn error(&self, title: &str, text: &str) {
        log::error!("{title}: {text}");
        self.desktop.message(
            Some(self.window.window()),
            MessageLevel::Error,
            title,
            text,
            Box::new(|| {}),
        );
    }

    /// Shows a failure to create or show a dialog.
    fn report_dialog_error(&self, opened: Result<(), slint::PlatformError>) {
        if let Err(error) = opened {
            self.error("Error", &format!("The dialog could not be opened: {error}"));
        }
    }
}

// ---- Rules and Texture format selection

impl App {
    /// Connects the controls that trigger Admission Rules, Archive Rules
    /// refreshes, or Archive Limit provenance updates.
    fn wire_rules(&self) {
        let ui = &self.window;
        ui.on_game_selected(self.with_arg(|app, _| app.profile_form.refresh_rules(&app.window)));
        ui.on_mode_activated(self.with_arg(|app, _| app.mode_activated()));
        ui.on_archive_limit_edited(self.with(|app| app.profile_form.archive_limit_edited()));
    }

    /// The Textures tab's Edit button: opens the unwanted-formats dialog over a
    /// scratch copy of every format, checked where the tab lists it.
    ///
    /// The dialog shows the scratch rows through a filter model; a checkbox's
    /// two-way binding writes through the filter into its scratch row, so the
    /// search hides rows without losing their state. OK replaces the tab's list
    /// with the checked rows in canonical order; Cancel and closing the dialog
    /// discard the scratch copy.
    fn edit_unwanted(&self) {
        let listed = self.profile_form.unwanted_formats(&self.window);
        let scratch = Rc::new(VecModel::from(
            UnwantedFormat::ALL
                .iter()
                .map(|format| FormatItem {
                    name: format.name().into(),
                    checked: listed.iter().any(|listed| listed == format.name()),
                })
                .collect::<Vec<_>>(),
        ));
        // Case-insensitive substring filter.
        let search = Rc::new(RefCell::new(String::new()));
        let filtered = Rc::new(FilterModel::new(scratch.clone(), {
            let search = search.clone();
            move |item: &FormatItem| item.name.to_lowercase().contains(search.borrow().as_str())
        }));

        let app = self.weak();
        let opened = self.formats_dialog.open(&self.window, || {
            let dialog = FormatsDialog::new()?;
            dialog.set_items(ModelRc::from(filtered.clone()));
            dialog.on_search_edited(move |text| {
                *search.borrow_mut() = text.to_lowercase();
                filtered.reset();
            });
            let confirm = app.clone();
            dialog.on_confirm(move || {
                let Some(app) = confirm.upgrade() else { return };
                let chosen: Vec<SharedString> = scratch
                    .iter()
                    .filter(|item| item.checked)
                    .map(|item| item.name)
                    .collect();
                app.profile_form.set_unwanted_formats(&app.window, chosen);
                app.formats_dialog.close();
            });
            let dismiss = app.clone();
            dialog.on_dismiss(move || {
                if let Some(app) = dismiss.upgrade() {
                    app.formats_dialog.close();
                }
            });
            Ok(dialog)
        });
        self.report_dialog_error(opened);
    }

    /// Applies the Admission Rules for the selected mode and shows the Several
    /// Mods tutorial box when Several Mods is chosen.
    fn mode_activated(&self) {
        self.profile_form.refresh_rules(&self.window);
        if self.profile_form.chosen_mode(&self.window) == OptimizationMode::SeveralMods {
            self.tutorial(
                "Several mods option",
                "You have selected the several mods option. This process may take a very long time, especially if you process BSA. \nThis process has only been tested on the Mod Organizer mods folder.",
                Box::new(|| {}),
            );
        }
    }
}

// ---- Application Log (#511)
impl App {
    /// Shows the process's Application Log in the Log tab, from the records
    /// logged since [`bootstrap_log`](crate::bootstrap_log) on; from here on,
    /// selecting a profile stamps a new log file, toggling debug logging
    /// switches the level in the current one, and Tools → Open log file opens
    /// it. `main` calls this once, right after [`App::new`]; later calls are
    /// ignored.
    ///
    /// The rows arrive on the event loop's next turns, so they show once the
    /// window runs.
    pub fn attach_log(&self, log: &'static ApplicationLog) {
        if self.log.get().is_some() {
            return;
        }
        // `Profiles::new(app_dir)` keeps `<app_dir>/profiles`; the log goes
        // beside it, under `<app_dir>/logs`.
        let attached = AttachedLog::attach(&self.window, log, self.profile_form.app_dir());
        // Fails only if the cell is already set, which the early return above
        // rules out: the window lives on one thread, so nothing set it since.
        let _ = self.log.set(attached);
    }

    /// The Application Log [`App::attach_log`] attached, if any; a run start
    /// redirects it (#510).
    pub fn application_log(&self) -> Option<&'static ApplicationLog> {
        self.log.get().map(AttachedLog::sink)
    }

    /// Moves the log to a fresh `logs/<profile>/yy.MM.dd.hh.mm.html` for the
    /// newly selected `profile`, at its debug choice. The startup profile is
    /// not stamped here: `main` bootstrapped the log for it, and a second stamp
    /// a minute later would drop the startup records from the tab.
    fn stamp_log(&self, profile: &str) {
        let Some(log) = self.log.get() else {
            return;
        };
        let debug = self.profile_form.debug_log();
        let path = log.stamp_path(profile);
        // The profile session's runs log to this file even when it cannot be
        // opened now: each run start retries it, and refuses to start without it.
        log.remember_run_log(path.clone());
        if let Err(error) = log.stamp(&path, debug) {
            self.error(
                "Profile",
                &format!("The profile's log file could not be opened: {error}"),
            );
        }
    }

    /// Tools → Enable debug log: switches the level and layout in the current
    /// file so logging carries on uninterrupted. While an Optimization Run is
    /// active, the running log is left alone and the next run start applies
    /// the new choice.
    fn debug_log_toggled(&self, debug: bool) {
        if self.runs.is_active() {
            return;
        }
        if let Some(log) = self.log.get()
            && let Err(error) = log.set_debug(debug)
        {
            self.error(
                "Error",
                &format!("The log file could not be reopened: {error}"),
            );
        }
    }

    /// Tools → Open log file: the file the log is writing to now. Every record
    /// is written unbuffered, so it holds everything up to the click.
    fn open_log(&self) {
        if let Some(log) = self.log.get() {
            self.desktop.open(&log.path().display().to_string());
        }
    }
}
