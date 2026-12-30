//! The options form into a Run Request.
//!
//! Given the selected profile and the options model, [`Options::run_request`]
//! validates the options and builds each run's Run Request. It reads no
//! profile file: given the Profile Capabilities the caller already holds, as
//! the GUI holds those of the `profile.ini` it loaded, it holds back the work
//! they do not support, and given none it leaves the profile to Preparing.
//! Preparing's read of the profile always has the last word, even over
//! capabilities a request was built with.
//!
//! Which options ask for which Requested Work is stated once, as the form's
//! [`WorkGroup`]s. A caller asks the same questions a run does:
//! [`OptimizationMode::admission`] builds a run's Admission Rules from its
//! mode and the Profile Capabilities the caller holds, and
//! [`WorkGroup::held_back`] answers whether those rules hold a whole group
//! back.

use std::path::PathBuf;

use cao_core::admission::Admission;
use cao_core::routing::{ExecutionMode, ProfileCapabilities, RequestedWork};
use cao_core::run::{
    ArchiveFinalizationChoices, MeshChoices, MeshLevel, ModSelection, ResizeRatio, ResizeSize,
    RunRequest, SourceCleanup, TextureChoices, TextureResizeChoice, WorkChoiceError, WorkChoices,
};

use crate::options::{OptimizationMode, Options};

/// Why the options cannot start a run. Nothing has run and nothing has changed.
///
/// The form's mode and folder are checked here; every Work Choice invariant is
/// checked only by its core constructor, whose [`WorkChoiceError`] this wraps.
/// The GUI shows these messages as they are in its Start Error box, so each
/// names the problem in the form's own terms.
#[derive(Debug, thiserror::Error)]
pub enum RunRequestError {
    /// A `mode` other than one mod or several mods, from a hand-edited file.
    #[error("This mode does not exist.")]
    UnsupportedMode(i32),
    /// A relative folder would resolve against the working directory.
    #[error("The selected folder `{}` is not an absolute path.", .0.display())]
    RelativeSelection(PathBuf),
    /// A Work Choice the form holds cannot be built: a Mesh level outside 0
    /// to 3, or a zero ratio or a zero or odd size for the resize mode the
    /// run uses.
    #[error(transparent)]
    WorkChoice(#[from] WorkChoiceError),
}

/// A part of the options form that asks for Requested Work: the one table of
/// which options request which work.
///
/// Every [`RequestedWork`] belongs to exactly one group. Mesh Reference
/// Maintenance and Texture conversion belong to none: they are no Requested
/// Work, since the form never asks for them and Preparing derives them from
/// the Conversion Preference.
///
/// It is a code name for parts of the form, not a domain term.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkGroup {
    /// Native Texture optimization, chosen by any Texture option.
    Textures,
    /// Standard and Terrain Mesh optimization, chosen by a Mesh level above 0
    /// or by resaving.
    ///
    /// Mesh Reference Maintenance is not in this group and does not enable
    /// the Meshes tab: Texture conversion drives it, and nothing on that tab
    /// affects it.
    Meshes,
    /// Animation optimization, chosen by the Animations option.
    Animations,
    /// Archive extraction, chosen by Extract BSA. Delete backups is one of its
    /// Work Choices.
    ArchiveExtraction,
    /// Archive creation, chosen by Create BSA.
    ArchiveCreation,
}

impl WorkGroup {
    /// Every work group, in the order of the [`RequestedWork`] each asks for.
    /// The order changes no Run Request, since [`RunRequest::new`] sorts the
    /// work it is given.
    const ALL: [Self; 5] = [
        Self::Textures,
        Self::Meshes,
        Self::Animations,
        Self::ArchiveExtraction,
        Self::ArchiveCreation,
    ];

    /// The Requested Work this group asks for when the options choose it.
    fn work(self) -> &'static [RequestedWork] {
        match self {
            Self::Textures => &[RequestedWork::NativeTextureOptimization],
            Self::Meshes => &[
                RequestedWork::StandardMeshOptimization,
                RequestedWork::TerrainMeshOptimization,
            ],
            Self::Animations => &[RequestedWork::AnimationOptimization],
            Self::ArchiveExtraction => &[RequestedWork::ArchiveExtraction],
            Self::ArchiveCreation => &[RequestedWork::ArchiveCreation],
        }
    }

    /// Whether `admission` holds this group back: true only when it admits
    /// none of the group's requested work.
    ///
    /// A partly supported group is not held back, since a Run Request asking
    /// for it carries its admitted part. An `admission` built without Profile
    /// Capabilities holds back no group.
    pub fn held_back(self, admission: &Admission) -> bool {
        !self.work().iter().any(|work| admission.admits(*work))
    }
}

impl OptimizationMode {
    /// The Admission Rules of a run in this mode, under the Profile
    /// Capabilities the caller holds. The window and [`Options::run_request`]
    /// both build theirs here, so they derive "Several Mods" from the options
    /// form's mode in one place.
    ///
    /// Core's [`RunRequest`] also builds an Admission of its own, from its Mod
    /// Selection, to cap the Work Choices it carries. The two agree because
    /// [`Options::run_request`] gives Several Mods, and only Several Mods, a
    /// Mod Selection that is Several Mods.
    ///
    /// An [`OptimizationMode::Unsupported`] mode counts as not Several Mods,
    /// so it caps no Mesh level; [`Options::run_request`] rejects that mode
    /// with [`RunRequestError::UnsupportedMode`] before it admits anything.
    /// `capabilities` of `None` hold back no work, and Preparing judges the
    /// Profile.
    pub fn admission(self, capabilities: Option<&ProfileCapabilities>) -> Admission {
        Admission::new(self == Self::SeveralMods, capabilities)
    }
}

impl Options {
    /// Builds the Run Request for these options under the profile identity
    /// `profile`: a pure function of the caller's intent that reads no profile
    /// file.
    ///
    /// The request asks for the work of each [`WorkGroup`] the options choose.
    /// Texture work is requested when any Texture option is on. Conversion of
    /// TGAs is never requested: Routing Policy compilation derives it during
    /// Preparing from the Conversion Preference of the profile read there.
    /// Mesh work is requested when the level is above 0 or resaving is on; it
    /// covers both Standard and Terrain Meshes.
    ///
    /// `capabilities` are the Profile Capabilities the caller already holds
    /// for `profile`, such as the GUI's from the `profile.ini` it loaded.
    /// Through core's [`Admission`], the request holds back the requested work
    /// they do not support, as its Several Mods rule holds back Mesh levels
    /// above Necessary; a held-back choice is neither a Start Error nor a
    /// Policy Conflict. A Dry Run holds back nothing: its request keeps the
    /// Archive work chosen, and its run mutates no Archive. `None` holds back
    /// nothing for capabilities, so the profile Preparing reads judges the
    /// request, and work it does not support fails the run there with a Policy
    /// Conflict. So do capabilities that went stale: Preparing's read always
    /// has the last word.
    ///
    /// The request also carries the form's Work Choices: its Texture, Mesh,
    /// Archive extraction and Archive Finalization choices, with ratio winning
    /// when both resize modes are on. They are carried whether or not their
    /// work is requested; requested work alone decides routing.
    ///
    /// # Errors
    /// The first [`RunRequestError`] found. The form's structure is checked
    /// first, its mode and then its selected folder, and its Work Choices only
    /// after that (the resize choice, then the Mesh level).
    pub fn run_request(
        &self,
        profile: &str,
        capabilities: Option<&ProfileCapabilities>,
    ) -> Result<RunRequest, RunRequestError> {
        let mod_selection: fn(PathBuf) -> ModSelection = match self.mode {
            OptimizationMode::SingleMod => ModSelection::SingleModRoot,
            OptimizationMode::SeveralMods => ModSelection::ChildModRoots,
            OptimizationMode::Unsupported(mode) => {
                return Err(RunRequestError::UnsupportedMode(mode));
            }
        };
        let selected = PathBuf::from(&self.user_path);
        // An empty folder is a structural Start Error the service reports itself.
        if !self.user_path.is_empty() && !selected.is_absolute() {
            return Err(RunRequestError::RelativeSelection(selected));
        }
        let mod_selection = mod_selection(selected);
        let work_choices = work_choices(self)?;

        let work: Vec<RequestedWork> = WorkGroup::ALL
            .into_iter()
            .filter(|group| self.chooses(*group))
            .flat_map(|group| group.work().iter().copied())
            .collect();
        let mode = ExecutionMode::from_dry_run(self.dry_run);
        // Only the capability rule holds back requested work. The Several Mods
        // rule caps the Mesh level, which `with_work_choices` applies to every
        // request itself, so applying it here too changes nothing.
        let work = self.mode.admission(capabilities).admitted_work(&work);
        Ok(RunRequest::new(profile, mode, mod_selection, work).with_work_choices(work_choices))
    }

    /// Whether these options choose `group`, so that a Run Request built from
    /// them asks for its requested work.
    fn chooses(&self, group: WorkGroup) -> bool {
        match group {
            WorkGroup::Textures => {
                self.textures_necessary
                    || self.textures_compress
                    || self.textures_mipmaps
                    || self.textures_resize_size
                    || self.textures_resize_ratio
            }
            WorkGroup::Meshes => self.requests_mesh_work(),
            WorkGroup::Animations => self.animations_optimization,
            WorkGroup::ArchiveExtraction => self.bsa_extract,
            WorkGroup::ArchiveCreation => self.bsa_create,
        }
    }

    /// Whether these options ask for Mesh work: a level above 0, or resaving,
    /// which is independent of the level, so resaving alone at level 0 still
    /// asks for it.
    fn requests_mesh_work(&self) -> bool {
        self.meshes_optimization_level > 0 || self.meshes_resave
    }
}

/// The Work Choices of `options`, each built by its core constructor, the only
/// place its invariant is checked.
///
/// Ratio wins when both resize modes are on: the form lets both be on, and a
/// run resizes one way. Only the resize mode the run uses is checked, so the
/// unused one may hold any value without keeping the run from starting.
///
/// # Errors
/// The first [`WorkChoiceError`] found: the resize choice's, then the Mesh
/// level's.
fn work_choices(options: &Options) -> Result<WorkChoices, WorkChoiceError> {
    let resize = if options.textures_resize_ratio {
        TextureResizeChoice::Ratio(ResizeRatio::new(
            options.textures_target_width_ratio,
            options.textures_target_height_ratio,
        )?)
    } else if options.textures_resize_size {
        TextureResizeChoice::Size(ResizeSize::new(
            options.textures_target_width,
            options.textures_target_height,
        )?)
    } else {
        TextureResizeChoice::None
    };
    Ok(WorkChoices {
        textures: TextureChoices {
            necessary: options.textures_necessary,
            compress: options.textures_compress,
            mipmaps: options.textures_mipmaps,
            resize,
        },
        meshes: MeshChoices {
            level: MeshLevel::new(options.meshes_optimization_level)?,
            headparts: options.meshes_headparts,
            resave: options.meshes_resave,
        },
        // "Delete backup" (`bBsaDeleteBackup`) removes an extracted Archive;
        // otherwise it is kept as a `.bak`.
        archive_extraction: if options.bsa_delete_backup {
            SourceCleanup::Remove
        } else {
            SourceCleanup::Backup
        },
        archive_finalization: ArchiveFinalizationChoices {
            compress: options.bsa_compress,
            delete_sources: options.bsa_delete_source,
            create_dummy_plugins: options.bsa_create_dummies,
            merge_incompressible: options.bsa_merge_incompressible,
            merge_textures: options.bsa_merge_textures,
        },
    })
}

#[cfg(test)]
mod tests {
    use cao_core::routing::RequestedWork;

    use super::WorkGroup;

    /// Every Requested Work, in [`work_position`] order.
    const ALL_WORK: [RequestedWork; 6] = [
        RequestedWork::NativeTextureOptimization,
        RequestedWork::StandardMeshOptimization,
        RequestedWork::TerrainMeshOptimization,
        RequestedWork::AnimationOptimization,
        RequestedWork::ArchiveExtraction,
        RequestedWork::ArchiveCreation,
    ];

    /// The index of `work` in [`ALL_WORK`]. The match has no wildcard arm, so
    /// a new Requested Work does not compile here until it is listed in
    /// [`ALL_WORK`] too, and the work-group tests then cover it.
    fn work_position(work: RequestedWork) -> usize {
        match work {
            RequestedWork::NativeTextureOptimization => 0,
            RequestedWork::StandardMeshOptimization => 1,
            RequestedWork::TerrainMeshOptimization => 2,
            RequestedWork::AnimationOptimization => 3,
            RequestedWork::ArchiveExtraction => 4,
            RequestedWork::ArchiveCreation => 5,
        }
    }

    #[test]
    fn every_requested_work_belongs_to_exactly_one_work_group() {
        for (position, work) in ALL_WORK.into_iter().enumerate() {
            assert_eq!(
                work_position(work),
                position,
                "{work:?} is listed out of place"
            );
            let groups: Vec<WorkGroup> = WorkGroup::ALL
                .into_iter()
                .filter(|group| group.work().contains(&work))
                .collect();
            assert_eq!(groups.len(), 1, "{work:?} belongs to {groups:?}");
        }
        // Mesh Reference Maintenance and Texture conversion are no Requested
        // Work, so no group can ask for them.
        let grouped: usize = WorkGroup::ALL.iter().map(|group| group.work().len()).sum();
        assert_eq!(grouped, ALL_WORK.len());
    }

    #[test]
    fn each_work_group_asks_for_its_own_requested_work() {
        use RequestedWork::*;
        let expected: [(WorkGroup, &[RequestedWork]); 5] = [
            (WorkGroup::Textures, &[NativeTextureOptimization]),
            (
                WorkGroup::Meshes,
                &[StandardMeshOptimization, TerrainMeshOptimization],
            ),
            (WorkGroup::Animations, &[AnimationOptimization]),
            (WorkGroup::ArchiveExtraction, &[ArchiveExtraction]),
            (WorkGroup::ArchiveCreation, &[ArchiveCreation]),
        ];
        assert_eq!(WorkGroup::ALL, expected.map(|(group, _)| group));
        for (group, work) in expected {
            assert_eq!(group.work(), work, "{group:?}");
        }
    }
}
