//! The composition root: `cao-gui`'s production wiring.
//!
//! Given the app directory, [`run_service`] wires a profile-backed Run
//! Configuration Provider into the Optimization Run Service that serves a
//! whole session. It holds no options-form rules: each run's Run Request is
//! built by [`Options::run_request`](cao_profiles::Options::run_request), and
//! carries all the run's intent.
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
    ArchiveSeams, AssetBackendFactory, BackendCreation, BackendCreationError, CancellationToken,
    MeshChoices, OptimizationRunService, RunConfigurationProvider, RunDiagnostic,
    RunDiagnosticCode, RunPhase, RunRequest, RunToolset, SelectedProfile, TextureChoices,
};
use cao_profiles::{PreparedProfile, ProfileSettings, Profiles};

use crate::animations::Hkxcmd;
use crate::archives::{ArchiveFileReader, ArchiveFileWriter, VolumeProbes};
use crate::backend::OptimizerBackend;
use crate::headparts::{HeadpartList, ScanCancelled, scan_headparts};
use crate::meshes::{MeshOptimizer, recognises_headparts};
use crate::profile::{mesh_target, texture_profile};

/// The production Optimization Run Service for the install at `app_dir`,
/// wired with the profile-backed Run Configuration Provider.
///
/// One service serves every run of a session: the provider captures nothing
/// per run, so each run's request, built by
/// [`Options::run_request`](cao_profiles::Options::run_request), carries all
/// its intent. Nothing is read from the profile now. Everything a run needs from the profile, including its Conversion Preference, is read
/// once by the provider during that run's Preparing, so an edit made before the
/// run starts is honoured. A request the profile's Profile Capabilities cannot
/// honour still starts, and its Preparing fails with a Policy Conflict Run
/// Failure.
///
/// Keep the service alive while its runs execute: dropping it cancels and
/// joins every run it still retains (ADR-0001).
pub fn run_service(app_dir: &Path) -> OptimizationRunService {
    // The provider's Run Toolset does the work.
    OptimizationRunService::new(Some(Arc::new(ProfileConfigurationProvider::new(app_dir))))
}

/// The Run Configuration Provider over a `profiles/` directory.
///
/// Each load delegates to [`Profile::load_for_run`](cao_profiles::Profile::load_for_run)
/// during Preparing, on the Run Worker, reading the profile the run's Run
/// Request names once and building the run's [`SelectedProfile`] and
/// production Run Toolset from that read. The run's Work Choices and Mod
/// Selection come from the same request, so the provider holds no per-run
/// state and can serve any number of runs.
struct ProfileConfigurationProvider {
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
    fn new(app_dir: &Path) -> Self {
        Self {
            profiles: Profiles::new(app_dir),
            hkxcmd: Hkxcmd::in_app_dir(app_dir),
        }
    }
}

impl RunConfigurationProvider for ProfileConfigurationProvider {
    /// Reads the profile `request` names once via
    /// [`Profile::load_for_run`](cao_profiles::Profile::load_for_run) and
    /// builds the run's Selected Profile and production Run Toolset from that
    /// read. Built only after every read succeeded, so work never sees a
    /// partial profile.
    ///
    /// The backend consumes the request's Texture and Mesh Work Choices
    /// directly, and the headpart scan walks the request's Mod Selection
    /// directory.
    fn load(&self, request: &RunRequest) -> Result<(SelectedProfile, RunToolset), Error> {
        let PreparedProfile {
            selected,
            archive_rules,
            settings,
            custom_headparts,
        } = self
            .profiles
            .open(request.profile_identity())
            .load_for_run()
            .map_err(|error| Error::ConfigurationLoading(error.to_string()))?;
        let choices = request.work_choices();
        let factory = OptimizerBackendFactory {
            textures: choices.textures,
            meshes: choices.meshes,
            selected_folder: request.mod_selection().directory().to_path_buf(),
            hkxcmd: self.hkxcmd.clone(),
            settings,
            archive_rules,
            custom_headparts,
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
            // The Run Toolset creates the backend lazily on the first Asset, so
            // a run with nothing to process never pays for the headpart scan or
            // the COM setup the backend needs.
            Box::new(factory),
            seams,
            archive_rules,
        );
        Ok((selected, toolset))
    }
}

/// The production backend factory: it lists the run's Headpart Meshes, then
/// creates the [`OptimizerBackend`] on the Run Worker.
///
/// The Run Toolset calls it on the first Routed Asset, after Archive
/// extraction, so the scan sees any plugin extraction produced.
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
    /// `profile.ini` from Preparing's read, which the backend's Texture Target
    /// and Mesh Target come from.
    settings: ProfileSettings,
    /// The Profile's Archive Rules from the same read, whose plugin extensions
    /// drive the headpart scan.
    archive_rules: ArchiveRules,
    /// The Headpart Meshes listed in `customHeadparts.txt`.
    custom_headparts: Vec<String>,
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
        let extensions = self.archive_rules.plugin_extensions;
        let scan = scan_headparts(
            &self.custom_headparts,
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
    /// Lists the Headpart Meshes, then creates the backend that recognises them.
    fn create(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<BackendCreation, BackendCreationError> {
        // List Headpart Meshes when creating the backend on the first Asset,
        // so the scan sees any plugin extraction produced.
        let Ok((headparts, diagnostics)) = self.list_headparts(stop) else {
            return Ok(BackendCreation::Cancelled);
        };
        let settings = &self.settings;
        let meshes =
            MeshOptimizer::new(self.meshes, mesh_target(settings)).with_headparts(headparts);
        // The Run Toolset calls this on the Run Worker, the thread that must
        // join COM, and contains a COM initialization failure as an unsafe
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
            backend: Box::new(backend),
            diagnostics,
        })
    }
}

#[cfg(test)]
mod tests {
    use cao_core::run::MeshLevel;

    use super::*;
    use crate::device::join_single_threaded_apartment;
    use crate::test_support::{app_dir, profile_options};

    /// The Run Request `Options::run_request` builds under the profile
    /// identity `profile` from the options saved in the `settings.ini` of the
    /// profile `saved_options_profile`, which need not be `profile`.
    fn saved_request(app: &Path, saved_options_profile: &str, profile: &str) -> RunRequest {
        profile_options(app, saved_options_profile)
            .run_request(profile, None)
            .unwrap()
    }

    /// `ProfileConfigurationProvider::load` delegates Preparing profile reads
    /// to `Profile::load_for_run` and maps `ProfileError` into
    /// `Error::ConfigurationLoading` with the exact error message.
    #[test]
    fn the_provider_delegates_to_load_for_run_and_maps_profile_errors() {
        let app = app_dir("provider-delegation");
        let provider = ProfileConfigurationProvider::new(&app);
        let expected = Profiles::new(&app).open("FO4").load_for_run().unwrap();

        let (selected, _toolset) = provider.load(&saved_request(&app, "FO4", "FO4")).unwrap();
        assert_eq!(selected, expected.selected);

        // Missing profile maps `ProfileError::Unavailable` into `ConfigurationLoading`.
        let missing_expected = Profiles::new(&app)
            .open("MissingProfile")
            .load_for_run()
            .unwrap_err()
            .to_string();
        let missing_error = provider
            .load(&saved_request(&app, "FO4", "MissingProfile"))
            .err()
            .expect("missing profile must fail provider load");
        assert!(
            matches!(&missing_error, Error::ConfigurationLoading(detail) if detail == &missing_expected),
            "{missing_error:?}"
        );

        // An unreadable auxiliary list maps `ProfileError::AuxiliaryList` into `ConfigurationLoading`.
        std::fs::create_dir(app.join("profiles/FO4/FilesToNotPack.txt")).unwrap();
        let aux_expected = Profiles::new(&app)
            .open("FO4")
            .load_for_run()
            .unwrap_err()
            .to_string();
        let aux_error = provider
            .load(&saved_request(&app, "FO4", "FO4"))
            .err()
            .expect("unreadable auxiliary list must fail provider load");
        assert!(
            matches!(&aux_error, Error::ConfigurationLoading(detail) if detail == &aux_expected),
            "{aux_error:?}"
        );
        assert!(
            aux_error.to_string().contains("FilesToNotPack.txt"),
            "{aux_error}"
        );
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
        let archive_rules = settings.archive_rules();
        let mut factory = OptimizerBackendFactory {
            textures: TextureChoices::default(),
            meshes,
            selected_folder: selection.clone(),
            hkxcmd: Hkxcmd::in_app_dir(&app_dir),
            settings,
            archive_rules,
            custom_headparts: Vec::new(),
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
