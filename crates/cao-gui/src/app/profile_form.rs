//! The main window's Profile form: owns the Profile catalog, Profile names and
//! tab bar models, loaded Profile state with explicit read and edit provenance,
//! settings-tab synchronization, and Admission Rule / Archive Rules display.
//!
//! [`ProfileForm`] exposes whole-transition methods and holds no `Desktop`
//! reference: fallible transitions return structured failure data so `App`
//! controls dialogs and logging.

use std::cell::RefCell;
use std::num::NonZeroU64;
use std::path::Path;
use std::rc::Rc;

use cao_archive_rules::{ArchiveRules, Game};
use cao_core::admission::Admission;
use cao_core::routing::ProfileCapabilities;
use cao_core::run::MeshLevel;
use cao_gui_ui::{AnimationsTab, BsaTab, MainWindow, MeshesTab, RuleDisplay, TabInfo, TexturesTab};
use cao_optimizers::profile::profile_capabilities;
use cao_optimizers::run_request::{self, WorkGroup};
use cao_profiles::{
    ArchiveSize, ClosedSet, CommonSettings, MeshFileVersion, MeshStreamVersion, MeshUserVersion,
    OptimizationMode, Options, Profile, ProfileError, ProfileSettings, Profiles, TextureFormat,
    UnwantedFormat,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::StartupError;

/// Bytes in one binary gigabyte (1024³): the maximum archive size is stored in
/// bytes and shown in GB.
const GIGABYTE: f64 = 1024.0 * 1024.0 * 1024.0;

/// The mode combo's modes, in combo index order.
const MODES: [OptimizationMode; 2] = [OptimizationMode::SingleMod, OptimizationMode::SeveralMods];
/// `TexturesTab.resize-mode` of the "By ratio" Downsizing radio.
const RESIZE_BY_RATIO: i32 = 0;
/// `TexturesTab.resize-mode` of the "By fixed size" Downsizing radio.
const RESIZE_BY_SIZE: i32 = 1;

/// Allowed ranges of the Downsizing spin boxes; loaded values are clamped into
/// them.
const RATIO_RANGE: (u32, u32) = (2, 10);
const SIZE_RANGE: (u32, u32) = (4, 4096);

/// Which files [`ProfileForm::save`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SaveScope {
    /// Persist only `common.ini` (used while an Optimization Run is active so
    /// locked Profile files remain untouched until the run finishes).
    CommonOnly,
    /// Persist `common.ini`, `settings.ini` (when loaded), and `profile.ini`
    /// (when readable).
    All,
}

/// What one save of the window could not write, each failure as the sentence
/// the user is shown.
#[derive(Debug, Default)]
pub(super) struct SaveFailures {
    /// Every failure, in the order the files were written.
    pub(super) messages: Vec<String>,
    /// Whether `profile.ini` was among them. A run reads its settings from
    /// that file, so a run must not start on a stale one (#545).
    pub(super) settings: bool,
}

/// The saved Profile state handed to `RunController` when starting an
/// Optimization Run.
pub(super) struct RunSnapshot {
    /// Selected Profile name.
    pub(super) profile: String,
    /// Last saved or loaded options.
    pub(super) options: Options,
    /// Loaded Profile Capabilities, or `None` when `profile.ini` could not be
    /// read.
    pub(super) capabilities: Option<ProfileCapabilities>,
}

/// Read provenance for the window's loaded `settings.ini` options.
enum OptionsState {
    /// Options read from the selected Profile's `settings.ini`. Saving writes
    /// them back to disk.
    Loaded(Options),
    /// Options carried over from a previous Profile (or defaults before the
    /// first load) because the selected Profile's `settings.ini` could not be
    /// read. Saving updates the in-memory copy without writing `settings.ini`,
    /// so carried-over options never overwrite this Profile.
    CarriedOver(Options),
}

impl OptionsState {
    fn get(&self) -> &Options {
        match self {
            Self::Loaded(options) | Self::CarriedOver(options) => options,
        }
    }

    fn is_loaded(&self) -> bool {
        matches!(self, Self::Loaded(_))
    }

    fn update(&mut self, options: Options) {
        match self {
            Self::Loaded(current) | Self::CarriedOver(current) => *current = options,
        }
    }
}

/// Edit provenance for the Maximum size spin box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveLimitSource {
    /// `profile.ini` gave no maximum Archive size and the user has not edited
    /// the spin box: it shows and follows the selected game's default Archive
    /// Limit and saves as [`ArchiveSize::NOT_GIVEN`].
    GameDefault,
    /// `profile.ini` gave a maximum Archive size or the user edited the spin
    /// box: Game combo changes leave the spin box alone, and saving updates
    /// `max_bsa_uncompressed_size` whenever the two-decimal displayed value
    /// differs from the loaded requested size.
    Explicit,
}

/// A readable `profile.ini` paired with its Archive Limit edit provenance.
struct LoadedSettings {
    settings: ProfileSettings,
    archive_limit: ArchiveLimitSource,
}

impl LoadedSettings {
    fn from_loaded(settings: ProfileSettings) -> Self {
        let archive_limit = if settings.max_bsa_uncompressed_size.requested().is_some() {
            ArchiveLimitSource::Explicit
        } else {
            ArchiveLimitSource::GameDefault
        };
        Self {
            settings,
            archive_limit,
        }
    }
}

/// The window's last loaded Profile state, which saving writes back to.
struct FormState {
    /// The selected Profile.
    profile: Profile,
    /// `common.ini`, as last loaded or saved.
    common: CommonSettings,
    /// The selected Profile's options and whether they were read from its
    /// `settings.ini`.
    options: OptionsState,
    /// The selected Profile's settings and Archive Limit provenance; `None`
    /// when its `profile.ini` could not be read, in which case it is never
    /// written either.
    settings: Option<LoadedSettings>,
}

impl FormState {
    /// The loaded Profile's Profile Capabilities: the ones that enable its
    /// tabs, that the window's rules show, and that a run's request is built
    /// with. `None` when its `profile.ini` could not be read.
    fn capabilities(&self) -> Option<ProfileCapabilities> {
        self.settings
            .as_ref()
            .map(|loaded| profile_capabilities(&loaded.settings))
    }

    /// Whether the Maximum size spin box tracks the Game combo's default
    /// Archive Limit rather than an explicit size.
    fn follows_game_default_archive_limit(&self) -> bool {
        matches!(
            self.settings,
            Some(LoadedSettings {
                archive_limit: ArchiveLimitSource::GameDefault,
                ..
            })
        )
    }
}

/// Owns the main window's Profile catalog, tab model, loaded form state,
/// settings-tab control synchronization, and Admission / Archive Rules display.
pub(super) struct ProfileForm {
    profiles: Profiles,
    state: RefCell<FormState>,
    profile_names: Rc<VecModel<SharedString>>,
    tabs: Rc<VecModel<TabInfo>>,
}

impl ProfileForm {
    /// Validates that `app_dir` contains at least one Profile and loads
    /// `common.ini`, before `MainWindow` is created.
    ///
    /// # Errors
    /// [`StartupError::NoProfiles`] when `profiles/` is empty, or
    /// [`StartupError::Profile`] when `common.ini` cannot be read.
    pub(super) fn open(app_dir: &Path) -> Result<Self, StartupError> {
        let profiles = Profiles::new(app_dir);
        let names = profiles.list();
        if names.is_empty() {
            return Err(StartupError::NoProfiles {
                path: profiles.root().to_owned(),
            });
        }
        let common = profiles.load_common()?;
        let current = profiles.resolve(&common.profile);
        let profile = profiles.open(&current);

        let profile_names = Rc::new(VecModel::from(
            names.iter().map(SharedString::from).collect::<Vec<_>>(),
        ));
        let tabs = Rc::new(VecModel::from(
            Tab::ALL
                .into_iter()
                .map(|tab| TabInfo {
                    id: tab.id().into(),
                    title: tab.title().into(),
                    enabled: true,
                })
                .collect::<Vec<_>>(),
        ));

        Ok(Self {
            profiles,
            state: RefCell::new(FormState {
                profile,
                common,
                options: OptionsState::CarriedOver(Options::default()),
                settings: None,
            }),
            profile_names,
            tabs,
        })
    }

    /// Attaches the Profile names and tab bar models, populates all combo box
    /// choices, applies `common.ini` preferences, and loads the resolved
    /// startup Profile. Returns any Profile load error messages in order.
    pub(super) fn initialize(&self, ui: &MainWindow) -> Vec<String> {
        ui.set_profiles(ModelRc::from(self.profile_names.clone()));
        ui.set_tabs(ModelRc::from(self.tabs.clone()));
        // Populate combo choices before any Profile is shown so every loaded
        // value maps to an item.
        show_choices(ui);

        let (dark_mode, show_advanced_settings, show_tutorial, current) = {
            let state = self.state.borrow();
            (
                state.common.dark_mode,
                state.common.show_advanced_settings,
                state.common.show_tutorial,
                state.profile.name().to_owned(),
            )
        };
        // Apply common preferences before loading the startup Profile.
        ui.set_dark(dark_mode);
        ui.set_show_advanced(show_advanced_settings);
        ui.set_show_tutorials(show_tutorial);

        self.load_profile(ui, &current)
    }

    /// Loads Profile `name` into the window: remembers it in `common.ini`,
    /// loads its options and settings with provenance tracking, syncs controls,
    /// refreshes rules, and updates tab enablement. Returns all load error
    /// messages in order.
    pub(super) fn load_profile(&self, ui: &MainWindow, name: &str) -> Vec<String> {
        let profile = self.profiles.open(name);
        let mut errors = Vec::new();
        let (capabilities, settings_read, follow_game_default) = {
            let mut state = self.state.borrow_mut();

            // Persist the selected Profile in `common.ini` immediately.
            state.common.profile = name.to_owned();
            if let Err(error) = self.profiles.save_common(&state.common) {
                errors.push(format!(
                    "The selected profile could not be remembered: {error}"
                ));
            }

            let options = match profile.load_options(state.options.get()) {
                Ok(options) => OptionsState::Loaded(options),
                Err(error) => {
                    errors.push(format!(
                        "The profile's options could not be read: {error}\n\nThe window keeps \
                         the options it showed, and changes to them are not saved into this \
                         profile until it is selected again."
                    ));
                    OptionsState::CarriedOver(state.options.get().clone())
                }
            };
            // Preparing's read: a Profile the run would refuse, including one
            // with a line a save would drop, is reported now and its
            // `profile.ini` is never saved.
            let settings = match profile.load_settings() {
                Ok(settings) => Some(LoadedSettings::from_loaded(settings)),
                Err(error) => {
                    errors.push(format!("The profile `{name}` could not be read: {error}"));
                    None
                }
            };

            if let Some(index) = self
                .profile_names
                .iter()
                .position(|candidate| candidate == name)
            {
                ui.set_profile_index(index as i32);
            }
            if let Some(loaded) = &settings {
                show_settings(ui, &loaded.settings);
            }
            show_options(ui, options.get());
            ui.set_base_profile(profile.is_base());

            state.profile = profile;
            state.options = options;
            state.settings = settings;
            (
                state.capabilities(),
                state.settings.is_some(),
                state.follows_game_default_archive_limit(),
            )
        };

        // Rules also apply to loaded combinations (such as Several Mods with
        // Full Meshes) so controls show what a run will actually do while
        // preserving the user's underlying choices. Evaluate `Admission` once
        // and reuse it for tab enablement.
        let admission = apply_rules(ui, capabilities.as_ref(), follow_game_default);
        self.enable_tabs(ui, &admission, settings_read);
        errors
    }

    /// Recomputes Admission Rule and Archive Rules display for the window's
    /// current mode, Game combo, and loaded Profile Capabilities.
    pub(super) fn refresh_rules(&self, ui: &MainWindow) {
        let (capabilities, follow_game_default) = {
            let state = self.state.borrow();
            (
                state.capabilities(),
                state.follows_game_default_archive_limit(),
            )
        };
        apply_rules(ui, capabilities.as_ref(), follow_game_default);
    }

    /// Records that the user edited the Maximum size spin box, switching its
    /// provenance from [`ArchiveLimitSource::GameDefault`] to
    /// [`ArchiveLimitSource::Explicit`]. No-op when `profile.ini` could not be
    /// read.
    pub(super) fn archive_limit_edited(&self) {
        if let Some(loaded) = &mut self.state.borrow_mut().settings {
            loaded.archive_limit = ArchiveLimitSource::Explicit;
        }
    }

    /// Saves `common.ini` and, for [`SaveScope::All`], reads back and saves
    /// `settings.ini` (when loaded) and `profile.ini` (when readable).
    pub(super) fn save(&self, ui: &MainWindow, scope: SaveScope) -> SaveFailures {
        let mut failures = SaveFailures::default();
        let mut state = self.state.borrow_mut();
        let state = &mut *state;

        state.common.show_advanced_settings = ui.get_show_advanced();
        state.common.dark_mode = ui.get_dark();
        state.common.show_tutorial = ui.get_show_tutorials();
        if let Err(error) = self.profiles.save_common(&state.common) {
            failures
                .messages
                .push(format!("The common settings could not be saved: {error}"));
        }

        if scope == SaveScope::CommonOnly {
            return failures;
        }

        // An unreadable `profile.ini` disables every asset tab, yet says
        // nothing of what the Profile supports, so its asset options are kept
        // as loaded (#580).
        let options = read_options(ui, state.options.get(), state.settings.is_some());
        // Carried-over options came from a previous Profile; saving them would
        // overwrite this Profile's own file once it is readable again (GUI-3).
        if state.options.is_loaded()
            && let Err(error) = state.profile.save_options(&options)
        {
            failures
                .messages
                .push(format!("The profile's options could not be saved: {error}"));
        }
        state.options.update(options);

        if let Some(loaded) = &mut state.settings {
            let settings = read_settings(ui, loaded);
            if let Err(error) = state.profile.save_settings(&settings) {
                failures.messages.push(format!(
                    "The profile's settings could not be saved: {error}"
                ));
                failures.settings = true;
            }
            loaded.settings = settings;
        }

        failures
    }

    /// Marks `not_first_start` and saves `common.ini` on the first launch.
    /// Returns `None` if the welcome message was already shown.
    pub(super) fn consume_first_start(&self) -> Option<Result<(), ProfileError>> {
        let mut state = self.state.borrow_mut();
        if state.common.not_first_start {
            return None;
        }
        state.common.not_first_start = true;
        Some(self.profiles.save_common(&state.common))
    }

    /// Returns the last saved Profile identity, options, and Profile
    /// Capabilities for starting an Optimization Run.
    pub(super) fn run_snapshot(&self) -> RunSnapshot {
        let state = self.state.borrow();
        RunSnapshot {
            profile: state.profile.name().to_owned(),
            options: state.options.get().clone(),
            capabilities: state.capabilities(),
        }
    }

    /// Whether debug logging is enabled for the loaded Profile.
    pub(super) fn debug_log(&self) -> bool {
        self.state.borrow().options.get().debug_log
    }

    /// The optimization mode currently shown by the mode combo.
    pub(super) fn chosen_mode(&self, ui: &MainWindow) -> OptimizationMode {
        chosen_mode(ui)
    }

    /// The CAO install directory (parent of `profiles/`).
    pub(super) fn app_dir(&self) -> &Path {
        self.profiles.root().parent().unwrap_or(Path::new(""))
    }

    /// The tab bar's arrow, Home, and End keys (GUI-5): selects the enabled
    /// tab `delta` enabled tabs after the current one, or before it for a
    /// negative `delta`, stopping at the last or first enabled tab.
    pub(super) fn step_tab(&self, ui: &MainWindow, delta: i32) {
        let tabs: Vec<TabInfo> = self.tabs.iter().collect();
        let current = ui.get_current_tab();
        let Some(mut at) = tabs.iter().position(|tab| tab.id == current) else {
            return;
        };
        let forward = delta > 0;
        for _ in 0..delta.unsigned_abs() {
            let next = if forward {
                tabs[at + 1..]
                    .iter()
                    .position(|tab| tab.enabled)
                    .map(|offset| at + 1 + offset)
            } else {
                tabs[..at].iter().rposition(|tab| tab.enabled)
            };
            match next {
                Some(next) => at = next,
                None => break,
            }
        }
        ui.set_current_tab(tabs[at].id.clone());
    }

    /// Moves the tab at row `from` so it ends up at row `to`, as the tab bar
    /// asks when a dragged tab is released. Rows out of range are ignored; the
    /// tab order is session-only and not persisted.
    pub(super) fn move_tab(&self, from: i32, to: i32) {
        let count = self.tabs.row_count();
        let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
            return;
        };
        if from >= count || to >= count || from == to {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
    }

    /// The Profile names model for combo boxes and the Base Profile dialog.
    pub(super) fn profile_names(&self) -> ModelRc<SharedString> {
        ModelRc::from(self.profile_names.clone())
    }

    /// The Profile name at `index`, if in range.
    pub(super) fn profile_name(&self, index: i32) -> Option<SharedString> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.profile_names.row_data(index))
    }

    /// Validates a proposed new Profile name.
    pub(super) fn check_new_name(&self, name: &str) -> Result<(), ProfileError> {
        self.profiles.check_new_name(name)
    }

    /// Creates Profile `name` from `base` on disk and refreshes the Profile
    /// names model.
    pub(super) fn create_profile(&self, name: &str, base: &str) -> Result<(), ProfileError> {
        self.profiles.create(name, base)?;
        let names: Vec<SharedString> = self
            .profiles
            .list()
            .iter()
            .map(SharedString::from)
            .collect();
        self.profile_names.set_vec(names);
        Ok(())
    }

    /// Returns the unwanted Texture format names currently shown in the
    /// Textures tab.
    pub(super) fn unwanted_formats(&self, ui: &MainWindow) -> Vec<SharedString> {
        ui.global::<TexturesTab>().get_unwanted().iter().collect()
    }

    /// Replaces the unwanted Texture format names shown in the Textures tab.
    pub(super) fn set_unwanted_formats(&self, ui: &MainWindow, formats: Vec<SharedString>) {
        ui.global::<TexturesTab>()
            .set_unwanted(ModelRc::new(VecModel::from(formats)));
    }

    /// Enables the asset tabs whose work groups the window's `admission` does
    /// not hold back (none when `settings_read` is false, for an unreadable
    /// `profile.ini`), and moves the selection off a disabled tab to the first
    /// enabled one.
    fn enable_tabs(&self, ui: &MainWindow, admission: &Admission, settings_read: bool) {
        for row in 0..self.tabs.row_count() {
            let Some(mut tab) = self.tabs.row_data(row) else {
                continue;
            };
            tab.enabled =
                Tab::from_id(&tab.id).is_none_or(|id| tab_enabled(id, admission, settings_read));
            self.tabs.set_row_data(row, tab);
        }
        let current = ui.get_current_tab();
        if !self.tabs.iter().any(|tab| tab.id == current && tab.enabled)
            && let Some(tab) = self.tabs.iter().find(|tab| tab.enabled)
        {
            ui.set_current_tab(tab.id);
        }
    }
}

/// The tab bar's tabs, in its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Bsa,
    Meshes,
    Textures,
    Animations,
    Log,
}

impl Tab {
    /// Every tab, in the bar's order.
    const ALL: [Tab; 5] = [
        Tab::Bsa,
        Tab::Meshes,
        Tab::Textures,
        Tab::Animations,
        Tab::Log,
    ];

    /// The id the tab bar's `TabInfo` carries, which `main.slint` matches
    /// against `current-tab` to show the tab's page.
    fn id(self) -> &'static str {
        match self {
            Tab::Bsa => "bsa",
            Tab::Meshes => "meshes",
            Tab::Textures => "textures",
            Tab::Animations => "animations",
            Tab::Log => "log",
        }
    }

    /// The title the tab bar shows.
    fn title(self) -> &'static str {
        match self {
            Tab::Bsa => "BSA",
            Tab::Meshes => "Meshes",
            Tab::Textures => "Textures",
            Tab::Animations => "Animations",
            Tab::Log => "Log",
        }
    }

    /// The tab whose [`Tab::id`] is `id`, if any.
    fn from_id(id: &str) -> Option<Tab> {
        Tab::ALL.into_iter().find(|tab| tab.id() == id)
    }

    /// The work groups whose options this tab shows: the window's layout, and
    /// all it knows of which work a tab stands for. The Log tab shows none.
    fn work_groups(self) -> &'static [WorkGroup] {
        match self {
            Tab::Bsa => &[WorkGroup::ArchiveExtraction, WorkGroup::ArchiveCreation],
            Tab::Meshes => &[WorkGroup::Meshes],
            Tab::Textures => &[WorkGroup::Textures],
            Tab::Animations => &[WorkGroup::Animations],
            Tab::Log => &[],
        }
    }

    /// Whether this tab is enabled under the window's `admission`: when any
    /// work group it shows is not held back, so a partly supported group (a
    /// Profile with Standard but not Terrain Meshes) keeps its tab. The Log
    /// tab is always enabled.
    ///
    /// A disabled tab's options are still saved as the user left them
    /// ([`read_options`]); the run holds back their work. An `admission`
    /// built without Profile Capabilities holds back nothing, so a Profile
    /// whose `profile.ini` could not be read is handled separately by
    /// [`tab_enabled`].
    fn enabled_under(self, admission: &Admission) -> bool {
        self == Tab::Log
            || self
                .work_groups()
                .iter()
                .any(|group| !group.held_back(admission))
    }
}

/// Evaluates the window's [`Admission`] and [`ArchiveRules`] once and writes
/// `RuleDisplay` and `BsaTab` directly from them, returning the `Admission` so
/// Profile load can reuse it for tab enablement.
///
/// Every rule forces only what a control shows; none writes the user's choice
/// in `BsaTab` or `MeshesTab`, so previewing FO4 or choosing Several Mods
/// leaves saved choices intact and restores them once the rule lifts.
///
/// - **Admission Rules** (derived via [`run_request::admission`], the same
///   builder a Run Request uses):
///   - Several Mods caps the Mesh level at Necessary, forcing the level radios
///     to Necessary with Medium and Full disabled while keeping "Process meshes"
///     toggleable.
///   - A missing Profile Capability holds back its work group, showing Extract
///     BSA, Create BSA, and Delete backups unchecked and disabled when their
///     Archive group is held back.
/// - **Archive Rules** (from [`ArchiveRules::for_profile`] for the Game combo):
///   - A game that keeps Textures in their own Archive (FO4) forces "Separate
///     textures BSA" checked and disabled.
///   - `BsaTab.archive-limit` is updated to the game's default only while
///     `follow_game_default` is true; an explicit size — including one above the
///     game's Archive Size Cap — stays untouched so hand-written values save
///     verbatim and reappear when switching back to an uncapped game.
///   - `BsaTab.archive-size-cap` always tracks the selected game's Archive Size
///     Cap (`0.0` when uncapped or no game is selected).
fn apply_rules(
    ui: &MainWindow,
    capabilities: Option<&ProfileCapabilities>,
    follow_game_default: bool,
) -> Admission {
    let admission = run_request::admission(chosen_mode(ui), capabilities);
    let bsa = ui.global::<BsaTab>();
    let archive_rules = game_default_rules(bsa.get_game_index());

    let extraction_held_back = WorkGroup::ArchiveExtraction.held_back(&admission);
    let display = ui.global::<RuleDisplay>();
    display.set_extract_forced_off(extraction_held_back);
    display.set_create_forced_off(WorkGroup::ArchiveCreation.held_back(&admission));
    display.set_delete_backups_forced_off(extraction_held_back);
    display.set_necessary_meshes_forced(admission.highest_mesh_level() == MeshLevel::NECESSARY);
    display.set_separate_textures_forced(
        archive_rules
            .as_ref()
            .is_some_and(ArchiveRules::keeps_textures_separate),
    );

    if follow_game_default && let Some(rules) = &archive_rules {
        bsa.set_archive_limit(gigabytes_of(rules.archive_limit()));
    }
    // 0 is the `.slint` side's "no cap".
    bsa.set_archive_size_cap(
        archive_rules
            .as_ref()
            .and_then(ArchiveRules::size_cap)
            .map_or(0.0, gigabytes_of),
    );

    admission
}

/// The Archive Rules of a Profile that gives no maximum Archive size, for the
/// game the Game combo shows at `game_index`; `None` for no selection.
fn game_default_rules(game_index: i32) -> Option<ArchiveRules> {
    game_at(game_index).map(|game| ArchiveRules::for_profile(game, None))
}

/// The mode the mode combo shows at `index`; `None` for no selection.
fn mode_at(index: i32) -> Option<OptimizationMode> {
    item(&MODES, index).copied()
}

/// The mode the mode combo shows, read once here for both Admission Rules
/// evaluation and [`read_options`], so display and persistence cannot disagree.
///
/// No selection, which [`show_options`] produces for an unsupported saved mode,
/// reads as Single Mod: no Mesh level cap is applied, and Single Mod is saved.
fn chosen_mode(ui: &MainWindow) -> OptimizationMode {
    mode_at(ui.get_mode_index()).unwrap_or(OptimizationMode::SingleMod)
}

/// The game the Game combo shows at `index`; `None` for no selection.
fn game_at(index: i32) -> Option<Game> {
    item(Game::ALL, index).copied()
}

/// Fills the Game, Version, User, Stream, and Output format combos with every
/// member of the typed Profile model's closed sets, in [`ClosedSet::ALL`]
/// order, so a combo index matches that set and every valid Profile value has
/// an item.
fn show_choices(ui: &MainWindow) {
    ui.global::<BsaTab>().set_games(choices(game_label));
    let meshes = ui.global::<MeshesTab>();
    meshes.set_versions(choices(version_label));
    meshes.set_users(choices(user_label));
    meshes.set_streams(choices(stream_label));
    ui.global::<TexturesTab>()
        .set_output_formats(choices(output_format_label));
}

/// A combo model holding `label` of each member of `T`, in [`ClosedSet::ALL`]
/// order.
fn choices<T: ClosedSet, L: Into<SharedString>>(label: fn(T) -> L) -> ModelRc<SharedString> {
    let labels: Vec<SharedString> = T::ALL.iter().map(|&member| label(member).into()).collect();
    ModelRc::new(VecModel::from(labels))
}

/// The Game combo's text for a game.
fn game_label(game: Game) -> &'static str {
    match game {
        Game::Tes5 => "Skyrim LE",
        Game::Sse => "SSE",
        Game::Fo4 => "FO4",
    }
}

/// The Version combo's text for a NIF file version: the games that use it,
/// then the version identifier (`V20_2_0_7`).
fn version_label(version: MeshFileVersion) -> String {
    let games = match version {
        MeshFileVersion::V20_0_0_5 => "Oblivion",
        MeshFileVersion::V20_2_0_7 => "Fallout 3 / Skyrim / Skyrim SE / Fallout 4",
    };
    format!("{games} (V{})", version.dotted().replace('.', "_"))
}

/// The User combo's text for a NIF user version: the games that use it.
fn user_label(user: MeshUserVersion) -> &'static str {
    match user {
        MeshUserVersion::V11 => "Oblivion (11)",
        MeshUserVersion::V12 => "Fallout 3 / Skyrim / Skyrim SE / Fallout 4 (12)",
    }
}

/// The Stream combo's text for a NIF stream version: the games that use it.
fn stream_label(stream: MeshStreamVersion) -> &'static str {
    match stream {
        MeshStreamVersion::V82 => "Oblivion / Fallout 3 (82)",
        MeshStreamVersion::V83 => "Skyrim (83)",
        MeshStreamVersion::V100 => "Skyrim SE (100)",
        MeshStreamVersion::V130 => "Fallout 4 (130)",
    }
}

/// The Output format combo's text for a Texture format: its kind, then its
/// `DXGI_FORMAT` name.
fn output_format_label(format: TextureFormat) -> String {
    let kind = match format {
        TextureFormat::Bc7Unorm => "BC7",
        TextureFormat::Bc5Unorm => "BC5",
        TextureFormat::Bc3Unorm => "BC3",
        TextureFormat::Bc1Unorm => "BC1",
        TextureFormat::R8G8B8A8Unorm => "Uncompressed",
    };
    format!("{kind} ({})", format.name())
}

/// The combo index of `member`, which [`show_choices`] gave an item.
fn choice_index<T: ClosedSet>(member: T) -> i32 {
    index_of(T::ALL, &member).expect("every member of a closed set is in its `ALL`")
}

/// Shows the options model (`settings.ini`) in the window.
fn show_options(ui: &MainWindow, options: &Options) {
    let bsa = ui.global::<BsaTab>();
    bsa.set_extract(options.bsa_extract);
    bsa.set_create(options.bsa_create);
    bsa.set_delete_backups(options.bsa_delete_backup);
    bsa.set_separate_incompressible(!options.bsa_merge_incompressible);
    bsa.set_separate_textures(!options.bsa_merge_textures);
    bsa.set_create_dummies(options.bsa_create_dummies);
    bsa.set_compress(options.bsa_compress);
    bsa.set_delete_source(options.bsa_delete_source);

    let textures = ui.global::<TexturesTab>();
    // Leave the three sub-options as they were when unchecking the group.
    if options.textures_mipmaps || options.textures_compress || options.textures_necessary {
        textures.set_process(true);
        textures.set_necessary(options.textures_necessary);
        textures.set_compress(options.textures_compress);
        textures.set_mipmaps(options.textures_mipmaps);
    } else {
        textures.set_process(false);
    }

    textures.set_resize(options.textures_resize_size || options.textures_resize_ratio);
    // Prefer ratio when both flags are set, and keep the previous selection
    // when neither is set.
    if options.textures_resize_ratio {
        textures.set_resize_mode(RESIZE_BY_RATIO);
    } else if options.textures_resize_size {
        textures.set_resize_mode(RESIZE_BY_SIZE);
    }
    textures.set_size_width(clamp(options.textures_target_width, SIZE_RANGE));
    textures.set_size_height(clamp(options.textures_target_height, SIZE_RANGE));
    textures.set_ratio_width(clamp(options.textures_target_width_ratio, RATIO_RANGE));
    textures.set_ratio_height(clamp(options.textures_target_height_ratio, RATIO_RANGE));

    let meshes = ui.global::<MeshesTab>();
    meshes.set_process(true);
    match options.meshes_optimization_level {
        0 => meshes.set_process(false),
        // Update all three flags so the global stays exclusive while the
        // Meshes page (whose RadioGroup would uncheck the others) is not shown.
        level @ 1..=3 => {
            meshes.set_necessary(level == 1);
            meshes.set_medium(level == 2);
            meshes.set_full(level == 3);
        }
        // Any other level enables the group while leaving the radios unchanged.
        _ => {}
    }
    meshes.set_resave(options.meshes_resave);
    meshes.set_headparts(options.meshes_headparts);

    ui.global::<AnimationsTab>()
        .set_necessary(options.animations_optimization);

    ui.set_debug_log(options.debug_log);
    ui.set_dry_run(options.dry_run);
    // An unsupported mode has no combo item, leaving the mode combo unselected.
    ui.set_mode_index(index_of(&MODES, &options.mode).unwrap_or(-1));
    ui.set_user_path(options.user_path.as_str().into());
}

/// Whether the tab bar enables `tab` for the loaded Profile, under the
/// window's `admission` ([`Tab::enabled_under`]).
///
/// `settings_read` is false when the Profile's `profile.ini` could not be
/// read, as for [`read_options`]. Every asset tab is then disabled, so the
/// user cannot edit options for a Profile CAO does not understand, and
/// [`read_options`] keeps them as loaded.
fn tab_enabled(tab: Tab, admission: &Admission, settings_read: bool) -> bool {
    tab == Tab::Log || (settings_read && tab.enabled_under(admission))
}

/// Reads the options model back from the window, over `current`: the options
/// last loaded, which keep fields the window does not show (`bBsaProcessContent`,
/// and the Mesh level when no level radio is checked).
///
/// The user's choices are read as the controls hold them. Neither a Dry Run,
/// Several Mods, nor a missing Profile Capability changes what is saved.
///
/// `settings_read` is false when the Profile's `profile.ini` could not be
/// read. Every BSA, Texture, Mesh, and Animation option of `current` is then
/// kept, and only Dry Run, the mod path, the mode, and the debug log are read
/// (#580).
fn read_options(ui: &MainWindow, current: &Options, settings_read: bool) -> Options {
    let mut options = current.clone();

    options.dry_run = ui.get_dry_run();
    options.user_path = clean_path(&ui.get_user_path());
    // No selection reads as Single Mod (see `chosen_mode`).
    options.mode = chosen_mode(ui);
    options.debug_log = ui.get_debug_log();

    // An unreadable Profile shows every asset tab disabled, so the user cannot
    // have changed an asset option. Keeping `current` preserves values the
    // controls cannot represent exactly (such as an out-of-range spin box
    // value or both resize modes enabled).
    if !settings_read {
        return options;
    }

    let bsa = ui.global::<BsaTab>();
    options.bsa_extract = bsa.get_extract();
    options.bsa_create = bsa.get_create();
    options.bsa_delete_backup = bsa.get_delete_backups();
    options.bsa_merge_incompressible = !bsa.get_separate_incompressible();
    options.bsa_merge_textures = !bsa.get_separate_textures();
    options.bsa_create_dummies = bsa.get_create_dummies();
    options.bsa_compress = bsa.get_compress();
    options.bsa_delete_source = bsa.get_delete_source();

    let textures = ui.global::<TexturesTab>();
    let textures_enabled = textures.get_process();
    options.textures_necessary = textures_enabled && textures.get_necessary();
    options.textures_mipmaps = textures_enabled && textures.get_mipmaps();
    options.textures_compress = textures_enabled && textures.get_compress();

    let resizing = textures.get_resize();
    options.textures_resize_size = resizing && textures.get_resize_mode() == RESIZE_BY_SIZE;
    options.textures_target_width = unsigned(textures.get_size_width());
    options.textures_target_height = unsigned(textures.get_size_height());
    options.textures_resize_ratio = resizing && textures.get_resize_mode() == RESIZE_BY_RATIO;
    options.textures_target_width_ratio = unsigned(textures.get_ratio_width());
    options.textures_target_height_ratio = unsigned(textures.get_ratio_height());

    let meshes = ui.global::<MeshesTab>();
    // With no radio checked, keep the Mesh optimization level last loaded.
    if meshes.get_necessary() {
        options.meshes_optimization_level = 1;
    } else if meshes.get_medium() {
        options.meshes_optimization_level = 2;
    } else if meshes.get_full() {
        options.meshes_optimization_level = 3;
    }
    if !meshes.get_process() {
        options.meshes_optimization_level = 0;
    }
    options.meshes_headparts = meshes.get_headparts();
    options.meshes_resave = meshes.get_resave();

    options.animations_optimization = ui.global::<AnimationsTab>().get_necessary();
    options
}

/// Shows the settings model (`profile.ini`) in the advanced groups. The Game,
/// Mesh Target, and Output format combos hold every value the typed model can,
/// so each always selects the loaded value, and every unwanted format has the
/// name the window lists it by.
fn show_settings(ui: &MainWindow, settings: &ProfileSettings) {
    let bsa = ui.global::<BsaTab>();
    // Show the Profile's requested Archive Limit when given, or the game's
    // default Archive Limit directly from `ArchiveRules` when not given.
    // Explicit sizes are kept unclamped here so hand-written values above the
    // game's Archive Size Cap stay intact until the user edits the spin box.
    let archive_limit = settings
        .max_bsa_uncompressed_size
        .requested()
        .unwrap_or_else(|| ArchiveRules::for_profile(settings.bsa_game, None).archive_limit());
    bsa.set_archive_limit(gigabytes_of(archive_limit));
    bsa.set_game_index(choice_index(settings.bsa_game));

    let meshes = ui.global::<MeshesTab>();
    meshes.set_user_index(choice_index(settings.meshes_user));
    meshes.set_stream_index(choice_index(settings.meshes_stream));
    meshes.set_version_index(choice_index(settings.meshes_file_version));

    let textures = ui.global::<TexturesTab>();
    textures.set_output_format_index(choice_index(settings.textures_format));
    textures.set_tga_conversion(settings.textures_convert_tga);
    textures.set_compress_interface(settings.textures_compress_interface);
    let names: Vec<SharedString> = settings
        .textures_unwanted_formats
        .iter()
        .map(|format| format.name().into())
        .collect();
    textures.set_unwanted(ModelRc::new(VecModel::from(names)));
}

/// Reads the settings model back from the advanced groups, over `current`, the
/// settings last loaded (and their Archive Limit provenance), which keep the
/// Profile Capabilities the window does not edit.
fn read_settings(ui: &MainWindow, current: &LoadedSettings) -> ProfileSettings {
    let mut settings = current.settings.clone();

    let bsa = ui.global::<BsaTab>();
    if let Some(&game) = item(Game::ALL, bsa.get_game_index()) {
        settings.bsa_game = game;
    }
    // A size not given shows the game's default until the user edits it, and
    // stays not given so the Profile continues following its game's default.
    //
    // The spin box's two decimals of a gigabyte cannot hold every size, and a
    // size written with a unit keeps its text only while unchanged, so an
    // unedited size is kept as loaded rather than re-derived. Compare values as
    // displayed so the spin box's own rounding does not count as an edit.
    if current.archive_limit == ArchiveLimitSource::Explicit {
        let shown = gigabytes(bsa.get_archive_limit());
        let loaded = current
            .settings
            .max_bsa_uncompressed_size
            .requested()
            .map(|bytes| gigabytes(gigabytes_of(bytes)));
        if loaded != Some(shown) {
            settings.max_bsa_uncompressed_size = archive_size(shown);
        }
    }

    let meshes = ui.global::<MeshesTab>();
    if let Some(&user) = item(MeshUserVersion::ALL, meshes.get_user_index()) {
        settings.meshes_user = user;
    }
    if let Some(&stream) = item(MeshStreamVersion::ALL, meshes.get_stream_index()) {
        settings.meshes_stream = stream;
    }
    if let Some(&version) = item(MeshFileVersion::ALL, meshes.get_version_index()) {
        settings.meshes_file_version = version;
    }

    let textures = ui.global::<TexturesTab>();
    if let Some(&format) = item(TextureFormat::ALL, textures.get_output_format_index()) {
        settings.textures_format = format;
    }
    settings.textures_convert_tga = textures.get_tga_conversion();
    settings.textures_compress_interface = textures.get_compress_interface();
    // The list only ever holds names `show_settings` and the dialog put there,
    // so every name maps back; duplicates are dropped by the same rule the read
    // of `profile.ini` applies, so the saved list loads back unchanged.
    settings.textures_unwanted_formats = UnwantedFormat::first_occurrences(
        textures
            .get_unwanted()
            .iter()
            .filter_map(|name| UnwantedFormat::from_name(&name)),
    );
    settings
}

/// Rounds the spin box's displayed gigabyte value to its two decimal places as
/// `f64`, avoiding `f32` representation drift when converting back to bytes.
fn gigabytes(shown: f32) -> f64 {
    format!("{shown:.2}").parse().unwrap_or_default()
}

/// `bytes` in the spin box's gigabytes (1024³ bytes each).
fn gigabytes_of(bytes: u64) -> f32 {
    (bytes as f64 / GIGABYTE) as f32
}

/// The maximum Archive size `shown` gigabytes stand for, as the spin box
/// displays them ([`gigabytes`]), truncated to whole bytes as the read of
/// `profile.ini` truncates a fraction. The spin box holds 0.01 to 99.99, so
/// the bytes always fit and are never 0.
fn archive_size(shown: f64) -> ArchiveSize {
    // `profile.ini` refuses an explicit `0`. The spin box's 0.01 GB minimum
    // keeps an edited size well above it, so 1 byte only stands in for a
    // value the box could never have shown.
    let bytes = NonZeroU64::new((shown * GIGABYTE) as u64).unwrap_or(NonZeroU64::MIN);
    ArchiveSize::from_bytes(bytes)
}

/// The index of `value` among a combo's item data.
fn index_of<T: PartialEq>(items: &[T], value: &T) -> Option<i32> {
    items
        .iter()
        .position(|item| item == value)
        .and_then(|index| i32::try_from(index).ok())
}

/// The item data at a combo index; `None` for no selection.
fn item<T>(items: &[T], index: i32) -> Option<&T> {
    usize::try_from(index)
        .ok()
        .and_then(|index| items.get(index))
}

/// Clamps a loaded model number into a spin box's valid range.
fn clamp(value: u32, (minimum, maximum): (u32, u32)) -> i32 {
    // The ranges are far below `i32::MAX`.
    value.clamp(minimum, maximum) as i32
}

/// A spin box value as the unsigned model number; spin boxes never go negative.
fn unsigned(value: i32) -> u32 {
    u32::try_from(value).unwrap_or_default()
}

/// Normalizes a typed folder path: converts backslashes to `/`, collapses
/// repeated separators and `.` segments, resolves `..` against preceding
/// segments, and strips trailing separators except at a root.
fn clean_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let path = path.replace('\\', "/");
    // A UNC path keeps its leading `//`; any other absolute path keeps one `/`.
    let (prefix, rest) = if let Some(rest) = path.strip_prefix("//") {
        ("//", rest)
    } else if let Some(rest) = path.strip_prefix('/') {
        ("/", rest)
    } else {
        ("", path.as_str())
    };

    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => match segments.last() {
                // A drive (`C:`) is the root of a relative-looking path.
                Some(&last) if last != ".." && !(segments.len() == 1 && is_drive(last)) => {
                    segments.pop();
                }
                // Above the root of an absolute path, `..` has nowhere to go.
                _ if !prefix.is_empty() || segments.first().is_some_and(|s| is_drive(s)) => {}
                _ => segments.push(".."),
            },
            segment => segments.push(segment),
        }
    }

    let mut cleaned = format!("{prefix}{}", segments.join("/"));
    // Keep a trailing `/` for a drive root (such as `C:/`) when the input had
    // a separator after the drive letter.
    if segments.len() == 1 && is_drive(segments[0]) && rest.len() > 2 {
        cleaned.push('/');
    }
    if cleaned.is_empty() {
        // Inputs containing only separators and `.` reduce to the root prefix,
        // or `.` when relative.
        return if prefix.is_empty() {
            ".".into()
        } else {
            prefix.into()
        };
    }
    cleaned
}

/// Whether a path segment is a drive, such as `C:`.
fn is_drive(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Fine-grained `ProfileCapability` combinations for `Tab::enabled_under` that
/// `profile.ini`'s four coarse booleans cannot express through the headless
/// window seam.
#[cfg(test)]
mod tests {
    use cao_core::admission::Admission;
    use cao_core::routing::{ProfileCapabilities, ProfileCapability};

    use super::Tab;

    /// The tabs enabled under `admission`, in the bar's order.
    fn enabled_tabs(admission: &Admission) -> Vec<Tab> {
        Tab::ALL
            .into_iter()
            .filter(|tab| tab.enabled_under(admission))
            .collect()
    }

    /// The tabs enabled for a Profile supporting only `capabilities`.
    fn enabled_for(capabilities: &[ProfileCapability]) -> Vec<Tab> {
        let capabilities = ProfileCapabilities::define(".bsa", capabilities);
        enabled_tabs(&Admission::new(false, Some(&capabilities)))
    }

    /// Admission built without Profile Capabilities holds back no work. The
    /// window's own rule for an unreadable `profile.ini` is separate.
    #[test]
    fn no_capabilities_known_enables_every_tab() {
        assert_eq!(enabled_tabs(&Admission::new(false, None)), Tab::ALL);
    }

    /// Either Archive group keeps the BSA tab enabled.
    #[test]
    fn the_bsa_tab_shows_both_archive_groups() {
        for capability in [
            ProfileCapability::ArchiveExtraction,
            ProfileCapability::ArchiveCreation,
        ] {
            assert_eq!(
                enabled_for(&[capability]),
                [Tab::Bsa, Tab::Log],
                "{capability:?}"
            );
        }
    }

    /// A partly supported Meshes group is not held back, so its tab stays
    /// enabled.
    #[test]
    fn standard_meshes_without_terrain_keep_the_meshes_tab() {
        assert_eq!(
            enabled_for(&[ProfileCapability::StandardMeshOptimization]),
            [Tab::Meshes, Tab::Log]
        );
    }

    #[test]
    fn each_other_asset_tab_shows_its_own_group() {
        let expected = [
            (ProfileCapability::TerrainMeshOptimization, Tab::Meshes),
            (ProfileCapability::NativeTextureOptimization, Tab::Textures),
            (ProfileCapability::AnimationOptimization, Tab::Animations),
        ];
        for (capability, tab) in expected {
            assert_eq!(
                enabled_for(&[capability]),
                [tab, Tab::Log],
                "{capability:?}"
            );
        }
    }

    /// Mesh Reference Maintenance is in no work group, so it enables no tab.
    #[test]
    fn mesh_reference_maintenance_enables_no_tab() {
        assert_eq!(
            enabled_for(&[ProfileCapability::MeshReferenceMaintenance]),
            [Tab::Log]
        );
    }
}
