//! Texture loading, planning, and optimization.
//!
//! [`plan`] decides from a Texture's metadata, its path, the profile's
//! [`TextureProfile`], and the run's [`TextureRequest`] whether the Texture
//! needs resizing, compression, or mipmaps. Dry Run reports that decision and
//! Apply acts on it, so both share this single planning function.
//!
//! [`Texture::optimize`] applies a plan in order: decompress if needed, resize
//! without WIC, generate mipmaps, and convert or compress to the target format.
//! Mipmap generation may use WIC, so the calling thread must have joined COM
//! ([`crate::device::initialize_com`]); the backend does that on the Run
//! Worker. BC6H and BC7 are encoded on the GPU when the caller provides a
//! [`GpuDevice`] and on the CPU otherwise; every other format is always encoded
//! on the CPU.
//!
//! After each step the tracked metadata is checked against the step's result;
//! every compared field must match.

use std::path::Path;

use cao_core::routing::TextureVariant;
use directxtex::{
    CP_FLAGS_NONE, DDS_FLAGS_NONE, DXGI_FORMAT, HResultError, Image, Rect, ScratchImage,
    TEX_ALPHA_MODE_OPAQUE, TEX_COMPRESS_DEFAULT, TEX_FILTER_DEFAULT, TEX_FILTER_FORCE_NON_WIC,
    TEX_FILTER_SEPARATE_ALPHA, TEX_THRESHOLD_DEFAULT, TGA_FLAGS_NONE, TexMetadata,
};

use crate::device::GpuDevice;

/// The profile's Texture Target and interface-compression rules from `profile.ini`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextureProfile {
    /// The format Textures are compressed to (`texturesFormat`).
    pub format: DXGI_FORMAT,
    /// Formats a Texture is converted away from (`texturesUnwantedFormats`).
    pub unwanted_formats: Vec<DXGI_FORMAT>,
    /// Whether interface Textures are compressed and mipmapped
    /// (`texturesCompressInterface`).
    pub compress_interface: bool,
}

/// The Texture Work Choices applied to one Texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextureRequest {
    /// Necessary optimization: convert incompatible Textures and TGAs.
    pub necessary: bool,
    /// Compress uncompressed Textures to the profile's format.
    pub compress: bool,
    /// Generate the full mip chain.
    pub mipmaps: bool,
    /// The size to halve towards, already worked out from a ratio or a fixed size.
    pub target: Option<(usize, usize)>,
}

/// The planned optimization steps for one Texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TexturePlan {
    /// The size after resizing; the current size when there is no resize.
    pub width: usize,
    pub height: usize,
    pub resize: bool,
    /// Convert to the profile's format.
    pub compress: bool,
    pub mipmaps: bool,
}

impl TexturePlan {
    /// Whether any optimization step is planned for this Texture.
    pub fn would_change(&self) -> bool {
        self.resize || self.compress || self.mipmaps
    }
}

/// Decides whether a Texture should be resized, compressed, or given mipmaps.
///
/// `name` is the path the Texture was loaded from. Any path containing
/// `interface` (case-insensitively) anywhere in that full path is treated as an
/// interface Texture, so a Mod Root under a folder named `interface` treats
/// every Texture as an interface Texture.
pub fn plan(
    info: &TexMetadata,
    name: &str,
    variant: TextureVariant,
    profile: &TextureProfile,
    request: &TextureRequest,
) -> TexturePlan {
    let (mut width, mut height) = (info.width, info.height);
    if let Some((target_width, target_height)) = request.target {
        while width > target_width && height > target_height {
            width /= 2;
            height /= 2;
        }
    }
    let resize = width != info.width || height != info.height;

    let is_interface = name.to_lowercase().contains("interface");
    let compress = (request.necessary
        && (is_incompatible(info, profile) || variant == TextureVariant::Convertible))
        || (request.compress
            && can_be_compressed(info, is_interface, profile)
            && info.format != profile.format);
    let mipmaps = request.mipmaps
        && info.mip_levels != optimal_mip_count(info.width, info.height)
        && can_have_mipmaps(info, is_interface, profile);

    TexturePlan {
        width,
        height,
        resize,
        compress,
        mipmaps,
    }
}

/// Whether the Texture is incompatible with the profile: an unwanted format,
/// an uncompressed cubemap without usable alpha, or a compressed Texture whose
/// sides are not powers of two.
fn is_incompatible(info: &TexMetadata, profile: &TextureProfile) -> bool {
    if profile.unwanted_formats.contains(&info.format) {
        return true;
    }
    let uncompressed = !info.format.is_compressed();
    let bad_alpha = info.get_alpha_mode() == TEX_ALPHA_MODE_OPAQUE || !info.format.has_alpha();
    let bad_cubemap = info.is_cubemap() && uncompressed && bad_alpha;
    let compressed_and_not_pow2 = !uncompressed && !is_power_of_two(info);
    bad_cubemap || compressed_and_not_pow2
}

/// Whether the Texture can be compressed: uncompressed, at least 4×4,
/// power-of-two sides, and not an interface Texture unless the profile
/// compresses those.
fn can_be_compressed(info: &TexMetadata, is_interface: bool, profile: &TextureProfile) -> bool {
    let interface_okay = profile.compress_interface || !is_interface;
    let bad_size = info.width < 4 || info.height < 4;
    interface_okay && !info.format.is_compressed() && !bad_size && is_power_of_two(info)
}

/// Whether the Texture can have mipmaps generated: at least 4×4, and not an
/// interface Texture unless the profile compresses those.
fn can_have_mipmaps(info: &TexMetadata, is_interface: bool, profile: &TextureProfile) -> bool {
    let interface_okay = !is_interface || profile.compress_interface;
    interface_okay && info.width >= 4 && info.height >= 4
}

/// Returns the number of levels in a full mip chain for `width` × `height`.
fn optimal_mip_count(mut width: usize, mut height: usize) -> usize {
    let mut count = 1;
    while width > 1 || height > 1 {
        width = (width >> 1).max(1);
        height = (height >> 1).max(1);
        count += 1;
    }
    count
}

fn is_power_of_two(info: &TexMetadata) -> bool {
    info.width.is_power_of_two() && info.height.is_power_of_two()
}

/// Why a Texture could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum TextureError {
    #[error("the file could not be read: {0}")]
    Read(#[from] std::io::Error),
    /// DirectXTex refused the bytes. `hresult` is its code and `message` the
    /// code's rendering; the error itself is not kept, because every accessor
    /// of `HResultError` consumes it and it is neither `Clone` nor `Copy`.
    #[error("DirectXTex could not decode the file: {message}")]
    Decode { hresult: u32, message: String },
    /// A typeless DDS format with no UNORM equivalent cannot be loaded.
    #[error("the typeless format {0:?} has no UNORM equivalent")]
    Typeless(DXGI_FORMAT),
    /// One DirectXTex step of applying a decision failed.
    #[error("DirectXTex could not {step} the Texture: {source}")]
    Process {
        step: &'static str,
        #[source]
        source: HResultError,
    },
    /// A conversion produced a format other than the one asked for.
    #[error("the conversion produced {produced:?} instead of {requested:?}")]
    UnexpectedFormat {
        requested: DXGI_FORMAT,
        produced: DXGI_FORMAT,
    },
    /// A step's result does not match the Texture's expected metadata.
    #[error("the result of the {step} step does not match the Texture: {detail}")]
    MetadataMismatch { step: &'static str, detail: String },
    /// An array item or cubemap face has no top-level image to copy when a
    /// partial mip chain is cut back.
    #[error("the Texture has no top-level image for item {0}")]
    MissingImage(usize),
}

impl From<HResultError> for TextureError {
    /// A decode failure, keeping the code so it can be classified later.
    fn from(error: HResultError) -> Self {
        let message = error.to_string();
        Self::Decode {
            hresult: error.into_underlying(),
            message,
        }
    }
}

impl TextureError {
    /// `E_OUTOFMEMORY`, which DirectXTex returns when an allocation fails.
    const E_OUTOFMEMORY: u32 = 0x8007_000E;

    /// Whether loading failed for a reason outside the file's content: it
    /// could not be read, or decoding it ran out of memory, as a very large
    /// Texture can on a busy machine. Such a file is not known to be corrupt.
    pub fn is_unreadable(&self) -> bool {
        match self {
            Self::Read(_) => true,
            Self::Decode { hresult, .. } => *hresult == Self::E_OUTOFMEMORY,
            _ => false,
        }
    }
}

/// Wraps a DirectXTex error with the step that raised it.
fn step(step: &'static str) -> impl FnOnce(HResultError) -> TextureError {
    move |source| TextureError::Process { step, source }
}

/// Checks that a step's `produced` metadata matches every invariant field of
/// `expected`. The mip count (which steps are expected to change) and
/// `misc_flags2` (alpha mode) are not compared.
///
/// # Errors
/// [`TextureError::MetadataMismatch`] naming `step` and the first field that
/// differs.
fn check_metadata(
    step: &'static str,
    expected: &TexMetadata,
    produced: &TexMetadata,
) -> Result<(), TextureError> {
    let mismatch = |field: &str, expected: &dyn std::fmt::Debug, produced: &dyn std::fmt::Debug| {
        Err(TextureError::MetadataMismatch {
            step,
            detail: format!("its {field} is {produced:?}, not {expected:?}"),
        })
    };
    if expected.width != produced.width {
        return mismatch("width", &expected.width, &produced.width);
    }
    if expected.height != produced.height {
        return mismatch("height", &expected.height, &produced.height);
    }
    if expected.depth != produced.depth {
        return mismatch("depth", &expected.depth, &produced.depth);
    }
    if expected.array_size != produced.array_size {
        return mismatch("array size", &expected.array_size, &produced.array_size);
    }
    if expected.misc_flags != produced.misc_flags {
        return mismatch("misc flags", &expected.misc_flags, &produced.misc_flags);
    }
    if expected.format != produced.format {
        return mismatch("format", &expected.format, &produced.format);
    }
    if expected.dimension != produced.dimension {
        return mismatch("dimension", &expected.dimension, &produced.dimension);
    }
    Ok(())
}

/// One loaded Texture: its pixels, its metadata and the path it came from.
pub struct Texture {
    image: ScratchImage,
    info: TexMetadata,
    name: String,
    variant: TextureVariant,
}

impl Texture {
    /// Loads a DDS (a Native Texture) or a TGA (a Convertible Texture).
    ///
    /// A typeless DDS format is reinterpreted as its UNORM equivalent; one that
    /// has none fails to load. The file is read whole and decoded from memory,
    /// so deeply nested paths work without path-length limits. Nothing on disk
    /// changes.
    ///
    /// # Errors
    /// [`TextureError`] when the file cannot be read or decoded.
    pub fn load(path: &Path, variant: TextureVariant) -> Result<Self, TextureError> {
        let bytes = std::fs::read(path)?;
        let mut info = TexMetadata::default();
        let mut image = match variant {
            TextureVariant::Native => {
                ScratchImage::load_dds(&bytes, DDS_FLAGS_NONE, Some(&mut info), None)?
            }
            TextureVariant::Convertible => {
                ScratchImage::load_tga(&bytes, TGA_FLAGS_NONE, Some(&mut info))?
            }
        };
        // Only DDS can carry a typeless format; a TGA never decodes to one.
        // `is_typeless(true)` also matches partially typeless formats.
        if variant == TextureVariant::Native && info.format.is_typeless(true) {
            let format = info.format.make_typeless_unorm();
            if format.is_typeless(true) {
                return Err(TextureError::Typeless(info.format));
            }
            info.format = format;
            // `override_format` fails only when bits per pixel differ, which
            // `make_typeless_unorm` never changes.
            let _ = image.override_format(format);
        }
        Ok(Self {
            image,
            info,
            name: path.to_string_lossy().into_owned(),
            variant,
        })
    }

    /// The Texture's metadata, with a typeless format already made UNORM.
    pub fn metadata(&self) -> &TexMetadata {
        &self.info
    }

    /// The path the Texture was loaded from, as text.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The loaded pixels.
    #[cfg(test)]
    fn image(&self) -> &ScratchImage {
        &self.image
    }

    /// Decides what to do with this Texture; see [`plan`].
    pub fn plan(&self, profile: &TextureProfile, request: &TextureRequest) -> TexturePlan {
        plan(&self.info, &self.name, self.variant, profile, request)
    }

    /// Applies the plan for `request` to the loaded pixels and reports whether
    /// they changed.
    ///
    /// The metadata tracked on the Texture is updated field by field and
    /// checked against each step's output rather than overwritten wholesale.
    ///
    /// Mipmap generation may go through WIC, so the calling thread must have
    /// joined COM ([`crate::device::initialize_com`]). BC6H and BC7 are
    /// encoded with `gpu` when one is available, and on the CPU otherwise.
    ///
    /// # Errors
    /// [`TextureError`] when a DirectXTex step fails or its result's metadata
    /// does not match the Texture's. The loaded pixels may then be partly
    /// processed; nothing on disk has changed.
    pub fn optimize(
        &mut self,
        profile: &TextureProfile,
        request: &TextureRequest,
        gpu: Option<&GpuDevice>,
    ) -> Result<bool, TextureError> {
        let plan = self.plan(profile, request);
        if !plan.would_change() {
            log::debug!("This texture does not need optimization.");
            return Ok(false);
        }
        // Capture the original format before decompressing, so a compressed
        // Texture that is only resized or mipmapped is compressed back to it.
        let mut target = self.info.format;
        let mut modified = false;
        if self.info.format.is_compressed() {
            log::debug!("Decompressing this texture.");
            let image = self
                .image
                .decompress(DXGI_FORMAT::DXGI_FORMAT_UNKNOWN)
                .map_err(step("decompress"))?;
            self.info.format = image.metadata().format;
            check_metadata("decompress", &self.info, image.metadata())?;
            self.image = image;
            modified = true;
        }
        let mut mipmaps = plan.mipmaps;
        if plan.resize {
            log::debug!("Resizing this texture.");
            modified |= self.resize(plan.width, plan.height)?;
            mipmaps = request.mipmaps
                && self.info.mip_levels != optimal_mip_count(self.info.width, self.info.height)
                && can_have_mipmaps(&self.info, self.is_interface(), profile);
        }
        if mipmaps {
            log::debug!("Generating mipmaps for this texture.");
            self.generate_mipmaps()?;
            modified = true;
        }
        if plan.compress {
            target = profile.format;
            log::debug!("Converting this texture to format: {target:?}");
        }
        // Cannot compress once the Texture is smaller than 4x4.
        if !can_be_compressed(&self.info, self.is_interface(), profile) {
            target = DXGI_FORMAT::DXGI_FORMAT_B8G8R8A8_UNORM;
        }
        modified |= self.convert(target, gpu)?;
        log::info!("Successfully processed texture: {}", self.name);
        Ok(modified)
    }

    /// The Texture as DDS file bytes, written with its tracked metadata.
    ///
    /// # Errors
    /// [`TextureError::Process`] when DirectXTex cannot encode it.
    pub fn save_dds(&self) -> Result<Vec<u8>, TextureError> {
        let blob = directxtex::save_dds(self.image.images(), &self.info, DDS_FLAGS_NONE)
            .map_err(step("save"))?;
        Ok(blob.buffer().to_vec())
    }

    /// Whether the loaded path contains `interface`, ignoring case.
    fn is_interface(&self) -> bool {
        self.name.to_lowercase().contains("interface")
    }

    /// Resizes towards the target: dimensions are rounded up to powers of
    /// two, and WIC is avoided so a large Texture is not expanded to 128-bit
    /// floats.
    fn resize(&mut self, mut width: usize, mut height: usize) -> Result<bool, TextureError> {
        if self.info.width <= width && self.info.height <= height {
            return Ok(false);
        }
        width = width.next_power_of_two();
        height = height.next_power_of_two();
        let image = self
            .image
            .resize(
                width,
                height,
                TEX_FILTER_SEPARATE_ALPHA | TEX_FILTER_FORCE_NON_WIC,
            )
            .map_err(step("resize"))?;
        let resized = image.metadata();
        self.info.width = resized.width;
        self.info.height = resized.height;
        self.info.mip_levels = 1;
        check_metadata("resize", &self.info, resized)?;
        self.image = image;
        Ok(true)
    }

    /// Generates the full mip chain, filtering alpha separately.
    ///
    /// A partial chain is first cut back to its top level, because DirectXTex
    /// generates mips from a single base image. The filter does not force the
    /// non-WIC path, so DirectXTex uses WIC for most 8-bit formats; the
    /// calling thread must have joined COM.
    fn generate_mipmaps(&mut self) -> Result<(), TextureError> {
        let levels = optimal_mip_count(self.info.width, self.info.height);
        if self.info.mip_levels != 1 && self.info.mip_levels != levels {
            let mut top = ScratchImage::default();
            let mut top_info = self.info;
            top_info.mip_levels = 1;
            top.initialize(&top_info, CP_FLAGS_NONE)
                .map_err(step("copy the top mip level of"))?;
            let whole = Rect {
                x: 0,
                y: 0,
                w: self.info.width,
                h: self.info.height,
            };
            for item in 0..self.info.array_size {
                let (Some(source), Some(destination)) =
                    (self.image.image(0, item, 0), top.image(0, item, 0))
                else {
                    return Err(TextureError::MissingImage(item));
                };
                // `ScratchImage` lends its images only by shared reference, so
                // the destination is described by a copy of its fields; the
                // pixels pointer still points into `top`, which nothing else
                // borrows while DirectXTex writes through it (#459).
                let mut destination = Image {
                    width: destination.width,
                    height: destination.height,
                    format: destination.format,
                    row_pitch: destination.row_pitch,
                    slice_pitch: destination.slice_pitch,
                    pixels: destination.pixels,
                };
                destination
                    .copy_rectangle(source, &whole, TEX_FILTER_SEPARATE_ALPHA, 0, 0)
                    .map_err(step("copy the top mip level of"))?;
            }
            self.info.mip_levels = top.metadata().mip_levels;
            self.image = top;
        }
        if self.info.width > 1 || self.info.height > 1 || self.info.depth > 1 {
            let image = self
                .image
                .generate_mip_maps(TEX_FILTER_SEPARATE_ALPHA, levels)
                .map_err(step("generate mipmaps for"))?;
            self.info.mip_levels = image.metadata().mip_levels;
            check_metadata("mipmap", &self.info, image.metadata())?;
            self.image = image;
        }
        Ok(())
    }

    /// Converts to `format`, compressing when it is a block format. Returns
    /// whether the pixels changed.
    ///
    /// BC6H and BC7 use `gpu` when one is available; a GPU compression failure
    /// fails the step rather than silently falling back to the CPU.
    fn convert(
        &mut self,
        format: DXGI_FORMAT,
        gpu: Option<&GpuDevice>,
    ) -> Result<bool, TextureError> {
        if format.is_compressed() {
            if self.info.format.is_compressed() || self.image.metadata().format == format {
                return Ok(false);
            }
            let image = match gpu.filter(|_| GpuDevice::encodes(format)) {
                Some(gpu) => gpu.compress(&self.image, format),
                None => self
                    .image
                    .compress(format, TEX_COMPRESS_DEFAULT, TEX_THRESHOLD_DEFAULT),
            }
            .map_err(step("compress"))?;
            self.info.format = image.metadata().format;
            check_metadata("compress", &self.info, image.metadata())?;
            self.image = image;
            return Ok(true);
        }
        if self.info.format == format {
            return Ok(false);
        }
        let image = self
            .image
            .convert(format, TEX_FILTER_DEFAULT, TEX_THRESHOLD_DEFAULT)
            .map_err(step("convert"))?;
        let produced = image.metadata().format;
        if produced != format {
            return Err(TextureError::UnexpectedFormat {
                requested: format,
                produced,
            });
        }
        self.info.format = produced;
        check_metadata("convert", &self.info, image.metadata())?;
        self.image = image;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
