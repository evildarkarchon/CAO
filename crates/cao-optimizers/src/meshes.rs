//! Mesh optimization with nifly (#504).
//!
//! [`MeshOptimizer`] loads a Mesh with `nifly-sys`, decides from the run's Mesh
//! Work Choices what `OptimizeFor` call, if any, the Mesh gets, and saves it.
//! Meshes are processed one at a time on the Run Worker: a [`Nif`] is `Send`
//! but not `Sync`, and a nifly call cannot be interrupted, so cancellation
//! waits for the Mesh in progress.
//!
//! Key optimization rules:
//!
//! - `scan()` checks whether the Mesh is not SSE-compatible or whether the
//!   Mesh Target is Skyrim LE, so under an LE target every valid Mesh scans as
//!   a critical issue.
//! - `OptimizeFor` converts only between Skyrim LE and SSE. For any other pair,
//!   an FO4 target included, it changes nothing.
//! - A Mesh changes when `OptimizeFor` converts it, when the medium level or
//!   above saves every valid Mesh again, or when Resave is on. A Mesh already
//!   in the Mesh Target's version is left alone quietly; one in a version that
//!   cannot be converted at all is logged as a warning. Dry Run predicts the
//!   same from the Mesh's version. A save that only reproduces the Mesh is
//!   then dropped by core. nifly's save reaches a fixed point within two saves
//!   (pinned by `nifly-sys`'s fixture tests), so a Mesh re-saved on every run
//!   is a change on the first run, at most once more on the second, and never
//!   after.
//!
//! A C++ exception inside nifly ([`NifError::Exception`]) is returned from
//! here like any other nifly error; the backend reports it as the failure of
//! the call that raised it, and an exception on load as content it cannot
//! decode, which Apply quarantines (see [`crate::backend`]).
//!
//! Headpart Meshes (#505) are those the run's [`HeadpartList`] names and those
//! on a facegen path. Each Mesh is matched by its game path within its Mod
//! Root, and Dry Run applies the facegen rule just as Apply does.

use std::path::Path;

use cao_core::routing::{ExecutionMode, MeshVariant};
use cao_core::run::{MeshChoices, MeshLevel};
use nifly_sys::{LoadOptions, Nif, NifError, NifVersion, OptimizeOptions, OptimizeReport};

use crate::headparts::HeadpartList;

/// Whether Headpart Meshes get their own rule: from the necessary level up.
/// Below it a run needs no headpart list.
pub(crate) fn recognises_headparts(choices: &MeshChoices) -> bool {
    choices.level >= MeshLevel::NECESSARY
}

/// What `scan()` makes of a loaded Mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scan {
    /// The Mesh is not valid; nothing is done with it.
    DoNotProcess,
    /// SSE-compatible under a target other than Skyrim LE: only the full
    /// level runs `OptimizeFor` on it.
    Good,
    /// The Mesh needs `OptimizeFor` from the necessary level up.
    CriticalIssue,
}

/// The Mesh optimizer of one run.
#[derive(Debug, Clone)]
pub struct MeshOptimizer {
    choices: MeshChoices,
    /// The Selected Profile's Mesh Target (`meshesFileVersion`, `meshesUser`,
    /// `meshesStream`).
    target: NifVersion,
    /// The run's Headpart Mesh list, from the profile and its plugins. Empty
    /// until [`MeshOptimizer::with_headparts`], when only the facegen rule
    /// applies.
    headparts: HeadpartList,
}

impl MeshOptimizer {
    /// An optimizer applying `choices`, converting towards `target`.
    pub fn new(choices: MeshChoices, target: NifVersion) -> Self {
        Self {
            choices,
            target,
            headparts: HeadpartList::default(),
        }
    }

    /// Whether every valid Mesh is saved again whatever `OptimizeFor` does:
    /// from the medium level up, or with Resave on. nifly's save itself
    /// updates bounds, drops unreferenced blocks and sorts them, which is the
    /// light optimization the medium level adds.
    fn resaves(&self) -> bool {
        self.choices.resave || self.choices.level >= MeshLevel::MEDIUM
    }

    /// This optimizer, recognising the Headpart Meshes `headparts` names.
    #[must_use]
    pub fn with_headparts(mut self, headparts: HeadpartList) -> Self {
        self.headparts = headparts;
        self
    }

    /// Loads the Mesh at `path`, as a terrain file for a Terrain Mesh.
    ///
    /// # Errors
    /// The [`NifError`] the load reported, logged here: [`NifError::Read`]
    /// when the file could not be read, otherwise nifly's refusal of its
    /// bytes.
    pub fn load(&self, path: &Path, variant: MeshVariant) -> Result<Nif, NifError> {
        log::trace!("Loading mesh: {}", path.display());
        let mut nif = Nif::new();
        let options = LoadOptions {
            is_terrain: variant == MeshVariant::Terrain,
        };
        nif.load(path, options)
            .inspect_err(|_| log::error!("Cannot load mesh: {}", path.display()))?;
        Ok(nif)
    }

    /// Serializes `nif` into NIF bytes, logging `path` for trace and error
    /// context.
    ///
    /// # Errors
    /// The [`NifError`] nifly's serialization reported; it is logged here.
    pub fn save_bytes(&self, nif: &mut Nif, path: &Path) -> Result<Vec<u8>, NifError> {
        log::trace!("Saving mesh: {}", path.display());
        nif.save_bytes()
            .inspect_err(|_| log::error!("Cannot save mesh: {}", path.display()))
    }

    /// Classifies a loaded Mesh: a valid Mesh is a critical issue when it is
    /// not SSE-compatible, or when the Mesh Target is Skyrim LE.
    fn scan(&self, nif: &mut Nif) -> Result<Scan, NifError> {
        if !nif.is_valid() {
            return Ok(Scan::DoNotProcess);
        }
        // Check SSE compatibility before the target so nifly errors surface consistently.
        if !nif.is_sse_compatible()? || self.target.is_sk() {
            Ok(Scan::CriticalIssue)
        } else {
            Ok(Scan::Good)
        }
    }

    /// Optimizes the loaded `nif` from `path` at the run's mesh level and
    /// reports whether the Mesh changed (Apply) or would change (Dry Run), so
    /// whether it must be saved.
    ///
    /// `OptimizeFor` is run on a Headpart Mesh (with head-part options) from
    /// the necessary level up, on a critical issue from the necessary level
    /// up, and on any Mesh at the full level; with head parts off, a Headpart
    /// Mesh gets none. The Mesh changed when that call converted it, and also,
    /// whatever the call did, from the medium level up or with Resave on
    /// (`Self::resaves`). A call nifly answers with a version mismatch changed
    /// nothing, so on its own it does not save the Mesh; see
    /// `Self::log_mismatch` for what is logged.
    ///
    /// Dry Run evaluates the same rules without touching `nif`, the facegen
    /// rule included, predicting the conversion from the Mesh's version as
    /// nifly decides it ([`NifVersion::converts_to`]).
    ///
    /// `path` is matched by its game path within `mod_root`, the Mod Root the
    /// attempt is attributed to, and logged; see `game_path`.
    ///
    /// # Errors
    /// The [`NifError`] a nifly call reported.
    pub fn optimize(
        &self,
        nif: &mut Nif,
        path: &Path,
        mod_root: &Path,
        mode: ExecutionMode,
    ) -> Result<bool, NifError> {
        let scan = self.scan(nif)?;
        if scan == Scan::DoNotProcess {
            return Ok(false);
        }
        let level = self.choices.level;
        let shown = path.display();
        let game_path = game_path(path, mod_root);
        // Both headpart matching rules are case-insensitive.
        let is_headpart = recognises_headparts(&self.choices)
            && (self.headparts.contains(&game_path)
                || game_path.to_lowercase().contains("facegen"));

        // Why `OptimizeFor` runs, if it does: the same in both modes.
        let reason = if is_headpart {
            if !self.choices.headparts {
                log::trace!("Headpart mesh ignored: {shown}");
            }
            self.choices
                .headparts
                .then_some("as an headpart due to necessary optimization")
        } else {
            match scan {
                Scan::Good if level >= MeshLevel::FULL => Some("due to full optimization"),
                Scan::CriticalIssue if level >= MeshLevel::NECESSARY => {
                    Some("due to necessary optimization")
                }
                _ => None,
            }
        };
        let version = nif.version()?;

        if mode == ExecutionMode::DryRun {
            let converts = reason.is_some() && version.converts_to(&self.target);
            if let Some(reason) = reason.filter(|_| converts) {
                log::info!("{shown} would be optimized {reason}");
            } else {
                if reason.is_some() {
                    self.log_mismatch(&shown, version);
                }
                if level >= MeshLevel::MEDIUM {
                    log::info!("{shown} would be optimized due to medium optimization");
                }
            }
            return Ok(converts || self.resaves());
        }

        let mut converted = false;
        if let Some(reason) = reason {
            let options = OptimizeOptions {
                target: self.target,
                head_parts: is_headpart,
                remove_parallax: false,
            };
            log::info!("Optimizing: {shown} {reason}");
            let report = nif.optimize_for(&options)?;
            if report.version_mismatch {
                self.log_mismatch(&shown, version);
            } else {
                log_report(&report);
                converted = true;
            }
        }
        Ok(converted || self.resaves())
    }

    /// Logs an `OptimizeFor` call that could not convert the Mesh, whose
    /// version is `version`.
    ///
    /// A Mesh already in the target's version is nothing to report beyond
    /// the verbose log: under a Skyrim LE target every valid Mesh scans as a
    /// critical issue, so each LE Mesh gets here on every run. Any other
    /// version, such as a Fallout or Oblivion Mesh in a Skyrim mod, cannot be
    /// converted at all, and the user is warned.
    fn log_mismatch(&self, shown: &std::path::Display<'_>, version: NifVersion) {
        let target = self.target;
        if version.file == target.file && version.stream == target.stream {
            log::trace!("{shown} is already in the target Mesh version");
        } else {
            log::warn!(
                "{shown} was not converted: its Mesh version (stream {}) cannot be converted \
                 to the target's (stream {}); only Skyrim LE and SSE Meshes convert",
                version.stream,
                target.stream
            );
        }
    }
}

/// The `/`-separated game path of the Mesh at `path` within `mod_root`, such
/// as `meshes/actors/hair.nif` (deviation 17).
///
/// Discovery joins every path it finds onto its canonical Mod Root, so the
/// prefix strips; a path spelled otherwise is resolved first, as the Run
/// Executor resolved it to attribute the attempt. A path still outside `mod_root`, or
/// any path when `mod_root` is empty (a standalone call), is matched whole.
fn game_path(path: &Path, mod_root: &Path) -> String {
    let within = |path: &Path| {
        (!mod_root.as_os_str().is_empty())
            .then(|| path.strip_prefix(mod_root).ok().map(Path::to_path_buf))
            .flatten()
    };
    let relative = within(path)
        .or_else(|| {
            cao_winfs::weakly_canonical(path)
                .ok()
                .and_then(|resolved| within(&resolved))
        })
        .unwrap_or_else(|| path.to_path_buf());
    relative.to_string_lossy().replace('\\', "/")
}

/// Logs what one `OptimizeFor` call that converted a Mesh did at the verbose
/// level. A version mismatch, which changes nothing, is logged by
/// [`MeshOptimizer::log_mismatch`] instead.
fn log_report(report: &OptimizeReport) {
    let list = |names: &[String]| format!("[{}]", names.join(", "));
    log::trace!(
        "Details of mesh optimization:\n\
         res.dupesRenamed: {}\n\
         res.shapesNormalsRemoved: {}\n\
         res.shapesParallaxRemoved: {}\n\
         res.shapesVColorsRemoved: {}\n\
         res.shapesPartTriangulated: {}\n\
         res.shapesTangentsAdded: {}",
        report.dupes_renamed,
        list(&report.shapes_normals_removed),
        list(&report.shapes_parallax_removed),
        list(&report.shapes_vcolors_removed),
        list(&report.shapes_part_triangulated),
        list(&report.shapes_tangents_added),
    );
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use cao_core::routing::{ExecutionMode, MeshVariant};
    use cao_core::run::{MeshChoices, MeshLevel};
    use nifly_sys::NifVersion;

    use super::MeshOptimizer;
    use crate::test_support::{scratch_dir, write};

    /// The bytes of nifly's fixture `name`.
    fn fixture(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../nifly-sys/vendor/nifly/tests")
            .join(name);
        std::fs::read(path).unwrap()
    }

    /// Dry Run applies the facegen rule, as Apply does, so it reports an
    /// SSE-compatible Mesh on a facegen path at the necessary level as one that
    /// would change.
    #[test]
    fn dry_run_applies_the_facegen_rule() {
        let dir = scratch_dir("headparts-dry-run-facegen");
        let mod_root = dir.join("FaceMod");
        let facegen = "meshes/actors/character/facegendata/facegeom/facemod.esp/00000801.nif";
        let le_mesh = fixture("TestNifFile_Animated_LE.nif");
        write(&mod_root, facegen, &le_mesh);
        write(&mod_root, "meshes/actors/character/plain.nif", &le_mesh);
        let choices = MeshChoices {
            level: MeshLevel::NECESSARY,
            headparts: true,
            resave: false,
        };
        let optimizer = MeshOptimizer::new(choices, NifVersion::SSE);
        let would_change = |relative: &str| {
            let path = mod_root.join(relative);
            let mut nif = optimizer.load(&path, MeshVariant::Standard).unwrap();
            optimizer
                .optimize(&mut nif, &path, &mod_root, ExecutionMode::DryRun)
                .unwrap()
        };

        assert!(would_change(facegen));
        assert!(!would_change("meshes/actors/character/plain.nif"));
    }

    /// Audit BE-6: Dry Run predicts from a Mesh's version what Apply's
    /// `OptimizeFor` call finds, so under TES5 at the necessary level it
    /// reports the SSE Mesh, which converts, and not the LE one, which cannot.
    #[test]
    fn a_dry_run_predicts_which_meshes_convert() {
        let dir = scratch_dir("mesh-dry-run-prediction");
        write(
            &dir,
            "le.nif",
            &fixture("TestNifFile_Optimize_LE_to_SE.nif"),
        );
        write(&dir, "sse.nif", &fixture("TestNifFile_Static_SE.nif"));
        let optimizer = MeshOptimizer::new(
            MeshChoices {
                level: MeshLevel::NECESSARY,
                headparts: true,
                resave: false,
            },
            NifVersion::SK,
        );
        let changes = |name: &str, mode| {
            let path = dir.join(name);
            let mut nif = optimizer.load(&path, MeshVariant::Standard).unwrap();
            optimizer.optimize(&mut nif, &path, &dir, mode).unwrap()
        };

        for (name, converts) in [("le.nif", false), ("sse.nif", true)] {
            assert_eq!(changes(name, ExecutionMode::DryRun), converts, "{name}");
            assert_eq!(changes(name, ExecutionMode::Apply), converts, "{name}");
        }
    }

    #[test]
    fn save_bytes_serializes_a_loaded_mesh_and_rejects_an_empty_handle() {
        let dir = scratch_dir("mesh-save-bytes");
        write(&dir, "sse.nif", &fixture("TestNifFile_Static_SE.nif"));
        let path = dir.join("sse.nif");
        let optimizer = MeshOptimizer::new(
            MeshChoices {
                level: MeshLevel::NECESSARY,
                headparts: false,
                resave: false,
            },
            NifVersion::SSE,
        );

        let mut nif = optimizer.load(&path, MeshVariant::Standard).unwrap();
        let saved = optimizer.save_bytes(&mut nif, &path).unwrap();
        assert_eq!(saved, fixture("TestNifFile_Static_SE_expected.nif"));

        let mut empty = nifly_sys::Nif::new();
        assert_eq!(
            optimizer.save_bytes(&mut empty, &path),
            Err(nifly_sys::NifError::NotLoaded)
        );
    }
}
