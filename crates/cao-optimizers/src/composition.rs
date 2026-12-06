//! The composition root: `cao-gui`'s production wiring.
//!
//! Given the app directory, [`run_service`] wires a profile-backed Run
//! Configuration Provider into the Optimization Run Service that serves a
//! whole session. It holds no options-form rules: each run's Run Request is
//! built by [`crate::run_request`], and carries all the run's intent.
//!
//! During each run's Preparing, the provider builds the production Run Toolset
//! from the same profile read as the run's Routing Policy and from the run's
//! Run Request, and a request that contradicts the profile's Profile
//! Capabilities fails there with a Policy Conflict. That read always has the
//! last word, even over capabilities a request was built with. The
//! integration tests go through them too, so they exercise the wiring users
//! run.
//!
//! Everything resolves against the app directory the caller passes: `profiles/`
//! and `bin/hkxcmd.exe` here, and later `logs/` (deviation 1). Only `cao-gui`'s
//! `main` derives that directory from the exe.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cao_archive_rules::ArchiveRules;
use cao_core::Error;
use cao_core::run::{
    ArchiveSeams, AssetAttemptAdapter, AssetBackendFactory, BackendCreation, BackendCreationError,
    CancellationToken, MeshChoices, OptimizationRunService, RunConfigurationProvider,
    RunDiagnostic, RunDiagnosticCode, RunPhase, RunRequest, RunToolset, SelectedProfile,
    TextureChoices,
};
use cao_profiles::{ProfileError, ProfileSettings, Profiles};

use crate::animations::Hkxcmd;
use crate::archives::{ArchiveFileReader, ArchiveFileWriter, VolumeProbes};
use crate::backend::OptimizerBackend;
use crate::headparts::{HeadpartList, ScanCancelled, scan_headparts};
use crate::meshes::{MeshOptimizer, recognises_headparts};
use crate::profile::{mesh_target, rules_and_capabilities, texture_profile};

/// The production Optimization Run Service for the install at `app_dir`,
/// wired with the profile-backed Run Configuration Provider.
///
/// One service serves every run of a session: the provider captures nothing
/// per run, so each run's request, built by
/// [`run_request`](crate::run_request::run_request), carries all its
/// intent. Nothing is read from the profile now. Everything a run needs from
/// the profile, including its Conversion Preference, is read once by the
/// provider during that run's Preparing, so an edit made before the run starts
/// is honoured. A request the profile's Profile Capabilities cannot honour
/// still starts, and its Preparing fails with a Policy Conflict Run Failure.
///
/// Keep the service alive while its runs execute: dropping it cancels and
/// joins every run it still retains (ADR-0001).
pub fn run_service(app_dir: &Path) -> OptimizationRunService {
    // The provider's Run Toolset does the work.
    OptimizationRunService::new(Some(Arc::new(ProfileConfigurationProvider::new(app_dir))))
}

/// What Preparing read from the selected profile for the backend and Archive
/// Finalization, pinned for the whole run. Core's share of the same read is
/// the [`SelectedProfile`]; these facts stay private to the production
/// provider, so core never learns DXGI formats or NIF versions.
#[derive(Debug)]
struct PreparedProfile {
    /// `profile.ini`.
    settings: ProfileSettings,
    /// The Profile's Archive Rules, built once from `settings`: the same
    /// value the Selected Profile's Archive extension came from, so Archive
    /// Finalization and the headpart scan follow exactly the rules routing
    /// used.
    archive_rules: ArchiveRules,
    /// The Headpart Meshes `customHeadparts.txt` lists, loaded alongside
    /// `FilesToNotPack.txt`.
    custom_headparts: Vec<String>,
}

/// The Run Configuration Provider over a `profiles/` directory.
///
/// Each load re-reads the profile the run's Run Request names
/// (`profile.ini`, `ignoredMods.txt`, `FilesToNotPack.txt` and
/// `customHeadparts.txt`) during Preparing, on the Run Worker. From that one
/// read it builds the run's [`SelectedProfile`] and its production Run
/// Toolset, so the run's work uses the very same profile facts its routing
/// did. The run's Work Choices and Mod Selection come from the same request,
/// so the provider holds no per-run state and can serve any number of runs.
pub struct ProfileConfigurationProvider {
    profiles: Profiles,
    /// The app directory's `bin/hkxcmd.exe`. It is never used to convert:
    /// each run's backend gets a fresh copy, so each run checks for the exe
    /// once.
    hkxcmd: Hkxcmd,
}

impl ProfileConfigurationProvider {
    /// A provider for the profiles and `hkxcmd.exe` of the install in
    /// `app_dir`.
    ///
    /// It reads nothing now: each run's profile, Work Choices and Mod
    /// Selection are read at load, from that run's Run Request.
    pub fn new(app_dir: &Path) -> Self {
        Self {
            profiles: Profiles::new(app_dir),
            hkxcmd: Hkxcmd::in_app_dir(app_dir),
        }
    }

    /// Reads the named profile once, returning the Selected Profile its
    /// routing compiles from and the backend's facts the run's work is built
    /// from.
    ///
    /// # Errors
    /// [`Error::ConfigurationLoading`] when `profile.ini` cannot be read, or
    /// `ignoredMods.txt`, `FilesToNotPack.txt` or `customHeadparts.txt`
    /// exists but cannot be read.
    fn read_profile(
        &self,
        profile_identity: &str,
    ) -> Result<(SelectedProfile, PreparedProfile), Error> {
        let failed = |error: ProfileError| Error::ConfigurationLoading(error.to_string());
        let profile = self.profiles.open(profile_identity);
        // The same strict read the GUI made when the Profile was selected, so
        // the run refuses exactly the Profiles the window reported.
        let settings = profile.load_settings().map_err(failed)?;
        let ignored_mods = profile.ignored_mods().map_err(failed)?;
        // A missing list is empty, and finalization logs a missing or empty
        // `FilesToNotPack.txt`; one that exists but cannot be read refuses the
        // run, as `ignoredMods.txt` does, rather than pack what it excludes.
        let files_to_not_pack = profile.files_to_not_pack().map_err(failed)?;
        let custom_headparts = profile.custom_headparts().map_err(failed)?;
        // Every Archive fact of the run comes from this one value: the
        // Archive extension routing compiles from here, and Archive
        // Finalization and the headpart scan's plugin extensions use it later.
        let (archive_rules, capabilities) = rules_and_capabilities(&settings);
        let selected = SelectedProfile::new(capabilities)
            .with_conversion_preference(settings.textures_convert_tga)
            .with_ignored_mods(ignored_mods)
            .with_packing_exclusions(files_to_not_pack);
        Ok((
            selected,
            PreparedProfile {
                settings,
                archive_rules,
                custom_headparts,
            },
        ))
    }
}

impl RunConfigurationProvider for ProfileConfigurationProvider {
    /// Reads the profile `request` names once and builds the run's Selected
    /// Profile and production Run Toolset from that read. Built only after
    /// every read succeeded, so work never sees a partial profile.
    ///
    /// The backend consumes the request's Texture and Mesh Work Choices
    /// directly, and the headpart scan walks the request's Mod Selection
    /// directory.
    fn load(&self, request: &RunRequest) -> Result<(SelectedProfile, RunToolset), Error> {
        let (selected, profile) = self.read_profile(request.profile_identity())?;
        let choices = request.work_choices();
        let archive_rules = profile.archive_rules;
        let factory = OptimizerBackendFactory {
            textures: choices.textures,
            meshes: choices.meshes,
            selected_folder: request.mod_selection().directory().to_path_buf(),
            hkxcmd: self.hkxcmd.clone(),
            profile,
        };
        // One reader serves discovery, extraction and finalization for the
        // whole run: the Toolset holds only this one.
        // Every production run wires Archive Finalization, so that an Apply
        // run always leaves its Mod Roots tidy: the phase packs only when the
        // Routing Policy requests Archive creation, and prunes empty
        // directories either way.
        let seams = ArchiveSeams {
            reader: Arc::new(ArchiveFileReader::default()),
            volume_probe: Arc::new(VolumeProbes),
            writer: Arc::new(ArchiveFileWriter),
        };
        // Core's Archive work reads its Archive choices from the request
        // itself, and the Run Executor binds the run's Execution Mode once
        // after Preparing, so neither enters the Toolset here.
        let toolset = RunToolset::new(
            // The adapter creates the backend on the first Asset, so a run
            // with nothing to process never pays for the headpart scan or the
            // COM setup the backend needs.
            Box::new(AssetAttemptAdapter::new(factory)),
            seams,
            archive_rules,
        );
        Ok((selected, toolset))
    }
}

/// The production backend factory: it lists the run's Headpart Meshes, then
/// creates the [`OptimizerBackend`] on the Run Worker.
///
/// The Asset attempt adapter calls it on the first Routed Asset, after
/// Archive extraction, so the scan sees any plugin extraction produced.
struct OptimizerBackendFactory {
    /// This run's Texture Work Choices.
    textures: TextureChoices,
    /// This run's Mesh Work Choices.
    meshes: MeshChoices,
    /// The selected folder, which the headpart scan walks whole (including
    /// mods with a Mod Exclusion).
    selected_folder: PathBuf,
    /// This run's copy of the app directory's `bin/hkxcmd.exe`, so each run
    /// checks for the executable once.
    hkxcmd: Hkxcmd,
    /// The profile Preparing read, which the backend's Texture Target, Mesh
    /// Target and custom Headpart Meshes come from.
    profile: PreparedProfile,
}

impl OptimizerBackendFactory {
    /// The run's Headpart Meshes, from the profile's `customHeadparts.txt` and
    /// every plugin under the selected folder.
    ///
    /// Only the necessary mesh level and above consult the list, so a run
    /// below it scans nothing. Each plugin that cannot be read is returned as
    /// a `PluginUnreadable` Run Diagnostic for the run to retain, and the scan
    /// carries on.
    ///
    /// # Errors
    /// [`ScanCancelled`] when `stop` is cancelled during the scan.
    fn list_headparts(
        &self,
        stop: &CancellationToken,
    ) -> Result<(HeadpartList, Vec<RunDiagnostic>), ScanCancelled> {
        if !recognises_headparts(&self.meshes) {
            return Ok((HeadpartList::default(), Vec::new()));
        }
        let profile = &self.profile;
        let extensions = profile.archive_rules.plugin_extensions;
        let scan = scan_headparts(
            &profile.custom_headparts,
            &self.selected_folder,
            extensions,
            &|| stop.is_cancelled(),
        )?;
        let diagnostics = scan
            .unreadable
            .into_iter()
            .map(|plugin| {
                RunDiagnostic::new(
                    RunDiagnosticCode::PluginUnreadable,
                    RunPhase::ProcessingAssets,
                    format!(
                        "The plugin's headparts cannot be read, so it names no Headpart Mesh: {}",
                        plugin.error
                    ),
                )
                .with_path(plugin.path)
            })
            .collect();
        Ok((scan.headparts, diagnostics))
    }
}

impl AssetBackendFactory for OptimizerBackendFactory {
    type Backend = OptimizerBackend;

    /// Lists the Headpart Meshes, then creates the backend that recognises them.
    fn create(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<BackendCreation<OptimizerBackend>, BackendCreationError> {
        // List Headpart Meshes when creating the backend on the first Asset,
        // so the scan sees any plugin extraction produced.
        let Ok((headparts, diagnostics)) = self.list_headparts(stop) else {
            return Ok(BackendCreation::Cancelled);
        };
        let settings = &self.profile.settings;
        let meshes =
            MeshOptimizer::new(self.meshes, mesh_target(settings)).with_headparts(headparts);
        // The adapter calls this on the Run Worker, the thread that must join
        // COM, and contains a COM initialization failure as an unsafe
        // Operation Failure. The scan's diagnostics travel with the error, so
        // the run still retains the plugins it could not read.
        let backend = match OptimizerBackend::new(
            self.textures,
            texture_profile(settings),
            meshes,
            self.hkxcmd.clone(),
        ) {
            Ok(backend) => backend,
            Err(error) => {
                return Err(BackendCreationError::new(error).with_diagnostics(diagnostics));
            }
        };
        Ok(BackendCreation::Created {
            backend,
            diagnostics,
        })
    }
}

#[cfg(test)]
mod tests {
    use cao_core::routing::{ProfileCapabilities, ProfileCapability};
    use cao_core::run::MeshLevel;

    use super::*;
    use crate::device::join_single_threaded_apartment;
    use crate::run_request::run_request;
    use crate::test_support::{app_dir, edit_profile, profile_options, write};

    /// The Run Request `run_request` builds under the profile identity `profile`
    /// from the options saved in the `settings.ini` of the profile
    /// `saved_options_profile`, which need not be `profile`.
    fn saved_request(app: &Path, saved_options_profile: &str, profile: &str) -> RunRequest {
        run_request(profile, &profile_options(app, saved_options_profile), None).unwrap()
    }

    /// The Selected Profile the production provider loads from the shipped FO4
    /// profile: its Profile Capabilities and Archive extension, its Conversion
    /// Preference, and the ignored-mods list and Packing Exclusions read with
    /// it, together with the Run Toolset built from the same read.
    #[test]
    fn the_provider_loads_the_selected_profile_from_the_profile_files() {
        let app = app_dir("provider-selected-profile");
        write(
            &app.join("profiles/SSE"),
            "ignoredMods.txt",
            b"# comment\n  Tool   Mod  \n\n",
        );
        write(
            &app.join("profiles/FO4"),
            "FilesToNotPack.txt",
            b"# comment\nreadme.txt\n  meshes/kept  \n",
        );

        // Built from the app directory alone: the run's intent comes from the
        // request each load is given.
        let provider = ProfileConfigurationProvider::new(&app);

        // FO4 has no ignoredMods.txt of its own, so it falls back to SSE's.
        // The contract's return type guarantees the Toolset is built.
        let (profile, _toolset) = provider.load(&saved_request(&app, "FO4", "FO4")).unwrap();

        // FO4 enables Textures and Archives, but neither Meshes nor Animations.
        // Mesh Reference Maintenance belongs to Texture conversion.
        assert_eq!(
            profile.capabilities(),
            &ProfileCapabilities::define(
                ".ba2",
                &[
                    ProfileCapability::NativeTextureOptimization,
                    ProfileCapability::ConvertibleTextureConversion,
                    ProfileCapability::MeshReferenceMaintenance,
                    ProfileCapability::ArchiveExtraction,
                    ProfileCapability::ArchiveCreation,
                ]
            )
        );
        assert!(profile.prefers_conversion());
        assert_eq!(profile.ignored_mods(), ["Tool Mod"]);
        assert_eq!(profile.packing_exclusions(), ["readme.txt", "meshes/kept"]);

        // The profile read is the one the request names.
        assert!(
            provider
                .load(&saved_request(&app, "FO4", "MissingProfile"))
                .is_err()
        );
    }

    /// Each load reads the profile afresh, as each run's Preparing does, so an
    /// edit between two loads is in the second Selected Profile.
    #[test]
    fn the_provider_loads_an_updated_selected_profile() {
        let app = app_dir("provider-updated");
        let provider = ProfileConfigurationProvider::new(&app);
        let request = saved_request(&app, "FO4", "FO4");
        let (first, _) = provider.load(&request).unwrap();
        assert!(first.prefers_conversion());

        // Edited between two loads, as between two runs' Preparing.
        edit_profile(&app, "FO4", "bsaGame", "4");
        edit_profile(&app, "FO4", "bsaEnabled", "false");
        edit_profile(&app, "FO4", "texturesConvertTga", "false");
        edit_profile(&app, "FO4", "meshesEnabled", "true");
        let (second, _) = provider.load(&request).unwrap();

        assert_eq!(
            second.capabilities(),
            &ProfileCapabilities::define(
                ".bsa",
                &[
                    ProfileCapability::NativeTextureOptimization,
                    ProfileCapability::ConvertibleTextureConversion,
                    ProfileCapability::StandardMeshOptimization,
                    ProfileCapability::TerrainMeshOptimization,
                    ProfileCapability::MeshReferenceMaintenance,
                ]
            )
        );
        assert!(!second.prefers_conversion());
    }

    /// Each auxiliary list that exists but cannot be read refuses the run at
    /// Preparing, naming the file, rather than reading as empty: an empty
    /// `FilesToNotPack.txt` would pack, and then delete, the loose files it keeps
    /// out of Archives (GUI-2).
    #[test]
    fn the_provider_rejects_an_unreadable_auxiliary_list() {
        for name in [
            "ignoredMods.txt",
            "FilesToNotPack.txt",
            "customHeadparts.txt",
        ] {
            let app = app_dir(&format!("provider-unreadable-{name}"));
            // A directory under the file's name exists but cannot be read as a file.
            std::fs::create_dir(app.join("profiles/FO4").join(name)).unwrap();
            let provider = ProfileConfigurationProvider::new(&app);
            let error = provider
                .load(&saved_request(&app, "FO4", "FO4"))
                .err()
                .unwrap_or_else(|| panic!("{name}: the run was not refused"));
            assert!(error.to_string().contains(name), "{name}: {error}");
        }
    }

    /// A plugin whose HDPT group claims more bytes than the file holds: an
    /// empty TES4 record, then a group header naming HDPT with a size of 1000.
    fn truncated_headpart_plugin() -> Vec<u8> {
        let mut bytes = vec![0; 48];
        bytes[..4].copy_from_slice(b"TES4");
        bytes[24..28].copy_from_slice(b"GRUP");
        bytes[28..32].copy_from_slice(&1000_u32.to_le_bytes());
        bytes[32..36].copy_from_slice(b"HDPT");
        bytes
    }

    /// Spec #546 review: when the backend cannot be created after the
    /// Headpart Mesh scan, the plugins the scan could not read are still
    /// handed back with the error, so the run retains them as it did when the
    /// backend's failure was a panic.
    ///
    /// COM fails on a thread that already joined a single-threaded apartment,
    /// which is the one backend failure a test can reach. This is a unit test
    /// because only the factory, not a run, can be put on such a thread.
    #[test]
    fn a_backend_failure_still_hands_back_the_unreadable_plugins() {
        let app_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let profile = Profiles::new(&app_dir).open("SSE");
        let selection = std::env::temp_dir().join("cao-optimizers-unit/backend-failure");
        // A missing directory is the expected case; anything else surfaces below.
        let _ = std::fs::remove_dir_all(&selection);
        std::fs::create_dir_all(&selection).unwrap();
        std::fs::write(selection.join("Broken.esp"), truncated_headpart_plugin()).unwrap();
        // The necessary Mesh level, so the headpart scan runs.
        let meshes = MeshChoices {
            level: MeshLevel::new(1).unwrap(),
            ..MeshChoices::default()
        };
        let settings = profile.load_settings().unwrap();
        let mut factory = OptimizerBackendFactory {
            textures: TextureChoices::default(),
            meshes,
            selected_folder: selection.clone(),
            hkxcmd: Hkxcmd::in_app_dir(&app_dir),
            profile: PreparedProfile {
                archive_rules: crate::profile::archive_rules(&settings),
                settings,
                custom_headparts: Vec::new(),
            },
        };

        // The thread exits after the attempt, leaving its apartment; neither
        // the backend nor the error is `Send`, so only their facts leave it.
        let created = std::thread::spawn(move || {
            join_single_threaded_apartment();
            match factory.create(&CancellationToken::new()) {
                Ok(_) => Ok(()),
                Err(failure) => Err((failure.error.to_string(), failure.diagnostics)),
            }
        })
        .join()
        .unwrap();

        let (message, diagnostics) = created.expect_err("COM cannot join the MTA on an STA thread");
        assert!(message.contains("Failed to initialize COM"), "{message}");
        let reported: Vec<_> = diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code, diagnostic.path.clone()))
            .collect();
        assert_eq!(
            reported,
            [(
                RunDiagnosticCode::PluginUnreadable,
                selection.join("Broken.esp")
            )]
        );
    }
}
