//! The [`AssetExecutionBackend`] spanning every optimizer in a run.
//!
//! [`OptimizerBackend`] holds the per-run optimizer settings the composition root
//! derives from the options model, and the profile's settings Preparing loaded. It
//! turns each Routed Asset's operations into optimizer calls with local Asset
//! lifetimes.
//!
//! Apply runs a Texture decision (see [`crate::textures`]), encoding BC6H and BC7
//! on the Run Worker's D3D11 device when it has one (#495), optimizes Meshes with
//! nifly at the run's mesh level (see [`crate::meshes`], #504), and converts
//! Animations with the app directory's `hkxcmd.exe` (see [`crate::animations`],
//! #502).
//!
//! Texture conversion routes every Mesh for Mesh Reference Maintenance, which
//! rewrites the Mesh's referenced TGA names to DDS (see
//! [`crate::mesh_references`], #506). The backend records the run's failed
//! conversions, through its
//! [`attempt_finished`](AssetExecutionBackend::attempt_finished) notification,
//! so a reference to a TGA that did not become a DDS keeps its name.

use std::path::Path;

use cao_core::execution::{
    AssetBackendError, AssetExecutionBackend, AssetExecutionResult, ExecutionTarget, LoadFailure,
};
use cao_core::routing::{
    AssetOperation, AssetOperations, ExecutionMode, MeshVariant, RoutedAsset, TextureVariant,
};

use nifly_sys::NifError;

use crate::animations::{HkxLayout, Hkxcmd, hkx_layout};
use crate::device::{ComUnavailable, GpuDevice, initialize_com};
use crate::mesh_references::{
    FailedTextureConversions, has_referenced_tga_texture, replace_referenced_tga_texture_names,
};
use crate::meshes::MeshOptimizer;
use crate::textures::{Texture, TextureError, TextureProfile, TextureRequest};

/// How the user asked Textures to be resized, from the Textures tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextureResize {
    #[default]
    None,
    /// Divide each side by these ratios (`iTexturesTarget*Ratio`); never zero.
    Ratio { width: u32, height: u32 },
    /// Halve towards this size (`iTexturesTarget*`); never zero.
    Size { width: u32, height: u32 },
}

/// The per-run Texture options, validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextureSettings {
    pub necessary: bool,
    pub compress: bool,
    pub mipmaps: bool,
    pub resize: TextureResize,
}

/// The Asset Execution Backend of one run, owned by its Run Worker.
///
/// It holds the Run Worker's D3D11 device for BC6H and BC7 (if available), the
/// run's Texture settings and profile, the Mesh optimizer and Animation
/// converter, and the run's failed Texture conversions. Each Asset is loaded,
/// processed, and dropped within a single backend call.
pub struct OptimizerBackend {
    textures: TextureSettings,
    texture_profile: TextureProfile,
    gpu: Option<GpuDevice>,
    meshes: MeshOptimizer,
    failed_conversions: FailedTextureConversions,
    hkxcmd: Hkxcmd,
}

impl OptimizerBackend {
    /// A backend applying `textures` under the profile's `texture_profile`,
    /// optimizing Meshes with `meshes` and converting Animations with `hkxcmd`.
    ///
    /// Creates a D3D11 device on the first adapter and joins the calling
    /// thread to COM's multithreaded apartment. Call it on the Run Worker that
    /// will use the backend: mipmap generation may go through WIC, and the
    /// device belongs to the thread that created it (spec #476).
    ///
    /// Without a device, BC6H and BC7 are encoded on the CPU, logging a
    /// warning.
    ///
    /// # Errors
    /// [`ComUnavailable`] when the thread cannot join the apartment.
    pub fn new(
        textures: TextureSettings,
        texture_profile: TextureProfile,
        meshes: MeshOptimizer,
        hkxcmd: Hkxcmd,
    ) -> Result<Self, ComUnavailable> {
        let gpu = GpuDevice::create(0)
            .inspect_err(|error| {
                log::warn!(
                    "DirectCompute is not available, using BC6H / BC7 CPU codec. \
                     Textures compression will be slower ({error})"
                );
            })
            .ok();
        initialize_com()?;
        Ok(Self {
            textures,
            texture_profile,
            gpu,
            meshes,
            failed_conversions: FailedTextureConversions::default(),
            hkxcmd,
        })
    }

    /// The Texture request one Routed Asset's operations make of the loaded
    /// Texture.
    ///
    /// Conversion forces necessary optimization; the user's choices apply only
    /// when the Asset also carries Optimization. A ratio resize divides the
    /// Texture's own size using integer division.
    fn texture_request(&self, operations: AssetOperations, texture: &Texture) -> TextureRequest {
        let optimize = operations.contains(AssetOperation::Optimization);
        let convert = operations.contains(AssetOperation::Conversion);
        let info = texture.metadata();
        let target = match self.textures.resize {
            _ if !optimize => None,
            TextureResize::None => None,
            TextureResize::Ratio { width, height } => {
                Some((info.width / width as usize, info.height / height as usize))
            }
            TextureResize::Size { width, height } => Some((width as usize, height as usize)),
        };
        TextureRequest {
            necessary: convert || (optimize && self.textures.necessary),
            compress: optimize && self.textures.compress,
            mipmaps: optimize && self.textures.mipmaps,
            target,
        }
    }
}

/// The [`LoadFailure`] of a Texture that did not load: unreadable when the
/// file could not be read or decoding ran out of memory, undecodable when
/// DirectXTex refused its content.
fn texture_load_failure(error: &TextureError) -> LoadFailure {
    if error.is_unreadable() {
        LoadFailure::Unreadable(error.to_string())
    } else {
        LoadFailure::Undecodable(error.to_string())
    }
}

/// The [`LoadFailure`] of a Mesh that did not load.
///
/// Only a file that could not be read is unreadable. A nifly load code and a
/// C++ exception are both about the bytes that were read: nifly does not
/// throw on its own, and the exceptions that reach here come from parsing,
/// such as `std::bad_alloc` from a count read out of a corrupt file. So both
/// are undecodable, and Apply quarantines the Mesh rather than meeting it
/// again on every run.
fn mesh_load_failure(error: &NifError) -> LoadFailure {
    match error {
        NifError::Read(_) => LoadFailure::Unreadable(error.to_string()),
        _ => LoadFailure::Undecodable(error.to_string()),
    }
}

impl AssetExecutionBackend for OptimizerBackend {
    fn optimize_texture(
        &mut self,
        path: &Path,
        variant: TextureVariant,
        operations: AssetOperations,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        log::debug!("Opening {} as a {variant:?} Texture", path.display());
        let mut texture = Texture::load(path, variant)
            .map_err(|error| AssetBackendError::Load(texture_load_failure(&error)))?;
        let convert = operations.contains(AssetOperation::Conversion);
        let request = self.texture_request(operations, &texture);

        if target.mode() == ExecutionMode::DryRun {
            let plan = texture.plan(&self.texture_profile, &request);
            log::info!("Analyzing texture: {}", texture.name());
            if !plan.would_change() {
                log::debug!("This texture does not need optimization.");
            }
            if plan.resize {
                log::debug!(
                    "This texture would be resized to {}x{}.",
                    plan.width,
                    plan.height
                );
            }
            if plan.mipmaps {
                log::debug!("This texture would have mipmaps generated.");
            }
            if plan.compress {
                log::debug!(
                    "This texture would be converted to format: {:?}",
                    self.texture_profile.format
                );
            }
            return Ok(());
        }

        log::debug!("Processing texture: {}", texture.name());
        let modified = texture
            .optimize(&self.texture_profile, &request, self.gpu.as_ref())
            .map_err(|error| {
                log::error!("Failed to optimize {}: {error}", texture.name());
                AssetBackendError::Operation(format!("Failed to optimize Texture: {error}"))
            })?;
        // Conversion always produces a new DDS, even from unchanged pixels.
        if (modified || convert)
            && let Some(staged) = target.stage()?
        {
            // The staged path already exists, empty; it is overwritten in place.
            let bytes = texture
                .save_dds()
                .map_err(|error| AssetBackendError::Save(error.to_string()))?;
            std::fs::write(staged, bytes)
                .map_err(|error| AssetBackendError::Save(error.to_string()))?;
        }
        Ok(())
    }

    /// Loads the Mesh with nifly, runs its requested optimization and/or Mesh
    /// Reference Maintenance operations, and saves any changes into the staged
    /// path in Apply.
    ///
    /// A Mesh that could not be read is unreadable; one nifly refuses, or
    /// throws on, is undecodable, which Apply quarantines (see
    /// [`mesh_load_failure`]). During Mesh Reference Maintenance, a reference
    /// to a Texture whose own conversion failed keeps its name, with a warning,
    /// and never fails the Mesh: reporting it unchanged keeps any other
    /// optimization saved.
    fn optimize_mesh(
        &mut self,
        path: &Path,
        variant: MeshVariant,
        operations: AssetOperations,
        mod_root: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        let mut nif = self
            .meshes
            .load(path, variant)
            .map_err(|error| AssetBackendError::Load(mesh_load_failure(&error)))?;
        let mode = target.mode();
        let mut would_change = false;

        if operations.contains(AssetOperation::Optimization) {
            would_change |= self
                .meshes
                .optimize(&mut nif, path, mod_root, mode)
                .map_err(|error| AssetBackendError::Operation(error.to_string()))?;
        }

        if operations.contains(AssetOperation::MeshReferenceMaintenance) {
            let mut withheld = false;
            let is_eligible = |reference: &[u8]| {
                let failed = self.failed_conversions.withholds(reference, path);
                withheld |= failed;
                !failed
            };
            if mode == ExecutionMode::DryRun {
                let ref_would_change = has_referenced_tga_texture(&mut nif, is_eligible)
                    .map_err(|error| AssetBackendError::ReferenceMaintenance(error.to_string()))?;
                // Detection stops at the first eligible reference, so this
                // reports at least one withheld rewrite, not a count.
                if withheld {
                    log::warn!(
                        "At least one referenced TGA Texture would keep its name because its \
                         own conversion failed during this run."
                    );
                }
                if ref_would_change {
                    log::info!("Referenced TGA Texture names would be replaced with DDS.");
                    would_change = true;
                }
            } else {
                let changed = replace_referenced_tga_texture_names(&mut nif, is_eligible)
                    .map_err(|error| AssetBackendError::ReferenceMaintenance(error.to_string()))?;
                if withheld {
                    log::warn!(
                        "Kept a referenced TGA Texture name because its own conversion failed \
                         during this run."
                    );
                }
                if changed {
                    log::trace!("Replaced referenced TGA Texture names with DDS.");
                    would_change = true;
                }
            }
        }

        if would_change && let Some(staged) = target.stage()? {
            self.meshes
                .save(&mut nif, staged)
                .map_err(|error| AssetBackendError::Save(error.to_string()))?;
        }
        Ok(())
    }

    /// Reads the Animation's header: one already in SSE's 64-bit format is
    /// unchanged, so neither mode stages anything or starts the converter for
    /// it (audit BE-7). One that cannot be read fails during evaluation. For
    /// anything else, Dry Run reports that it would be converted without
    /// starting the converter, and Apply converts it into the staged path.
    fn optimize_animation(
        &mut self,
        path: &Path,
        target: &mut ExecutionTarget<'_>,
    ) -> Result<(), AssetBackendError> {
        match hkx_layout(path) {
            Ok(HkxLayout::Packfile64) => {
                log::trace!("{} is already in SSE's 64-bit format.", path.display());
                return Ok(());
            }
            Ok(HkxLayout::Packfile32 | HkxLayout::Other) => {}
            Err(error) => {
                return Err(AssetBackendError::Evaluation(format!(
                    "Cannot read Animation {}: {error}",
                    path.display()
                )));
            }
        }
        match target.stage()? {
            None => {
                log::info!(
                    "{} would be converted to the appropriate format.",
                    path.display()
                );
                Ok(())
            }
            Some(staged) => self
                .hkxcmd
                .convert(path, staged)
                .map_err(|error| AssetBackendError::Operation(error.to_string())),
        }
    }

    /// Notes one finished attempt: a failed Texture conversion withholds the
    /// rewrite of every reference to that Texture in the Meshes attempted
    /// after it. The Asset attempt adapter calls it with each attempt's result
    /// before the next Asset executes.
    fn attempt_finished(&mut self, asset: &RoutedAsset, result: &AssetExecutionResult) {
        self.failed_conversions.record_attempt(asset, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audits BE-1 and BE-2: only a Mesh that could not be read escapes
    /// Quarantine. A C++ exception while parsing, such as `std::bad_alloc`
    /// from a corrupt count, used to panic on purpose and stop the run at the
    /// same file on every run; now it is content that cannot be decoded,
    /// with the exception's message as the detail.
    #[test]
    fn only_a_mesh_that_could_not_be_read_is_unreadable() {
        let read = NifError::Read("Access is denied. (os error 5)".to_owned());
        assert_eq!(
            mesh_load_failure(&read),
            LoadFailure::Unreadable(read.to_string())
        );
        for error in [
            NifError::Load { code: 1 },
            NifError::Load { code: 2 },
            NifError::Exception("bad allocation".to_owned()),
        ] {
            assert_eq!(
                mesh_load_failure(&error),
                LoadFailure::Undecodable(error.to_string()),
                "{error:?}"
            );
        }
    }

    /// Audit BE-2: a Texture that could not be read, or whose decode ran out
    /// of memory, is not known to be corrupt; anything else DirectXTex
    /// refuses is.
    #[test]
    fn a_texture_that_could_not_be_read_or_ran_out_of_memory_is_unreadable() {
        let denied = TextureError::Read(std::io::ErrorKind::PermissionDenied.into());
        let out_of_memory = TextureError::Decode {
            hresult: 0x8007_000E,
            message: "0x8007000E E_OUTOFMEMORY".to_owned(),
        };
        let invalid = TextureError::Decode {
            hresult: 0x8007_000D,
            message: "0x8007000D ERROR_INVALID_DATA".to_owned(),
        };

        for unreadable in [&denied, &out_of_memory] {
            assert_eq!(
                texture_load_failure(unreadable),
                LoadFailure::Unreadable(unreadable.to_string())
            );
        }
        assert_eq!(
            texture_load_failure(&invalid),
            LoadFailure::Undecodable(invalid.to_string())
        );
    }
}
