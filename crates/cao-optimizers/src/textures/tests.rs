//! White-box Texture tests: metadata comparison, pure planning decisions,
//! loading, GPU BC6H/BC7 encoding with CPU fallback, and the SSE Apply GPU BC7
//! byte-for-byte oracle.

use std::path::{Path, PathBuf};

use cao_core::routing::TextureVariant;
use cao_core::run::RunOutcome;
use directxtex::{
    CP_FLAGS_NONE, DDS_FLAGS_NONE, DXGI_FORMAT, DXGI_FORMAT_B5G6R5_UNORM, DXGI_FORMAT_BC1_UNORM,
    DXGI_FORMAT_BC6H_UF16, DXGI_FORMAT_BC7_UNORM, DXGI_FORMAT_R8G8B8A8_TYPELESS,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R32G32B32A32_FLOAT,
    DXGI_FORMAT_R32G32B32A32_TYPELESS, ScratchImage, TEX_ALPHA_MODE_OPAQUE, TEX_COMPRESS_DEFAULT,
    TEX_DIMENSION_TEXTURE2D, TEX_DIMENSION_TEXTURE3D, TEX_FILTER_DEFAULT, TEX_MISC_TEXTURECUBE,
    TEX_THRESHOLD_DEFAULT, TGA_FLAGS_NONE, TexMetadata,
};

use super::*;
use crate::composition::run_service;
use crate::device::{DeviceUnavailable, GpuDevice};
use crate::test_support::{
    app_dir, profile_options, scratch_dir, serial, start_and_wait, write, write_dds,
};

/// An adapter index no host has: device creation fails on it, which is how the
/// fallback tests force CPU encoding.
const MISSING_ADAPTER: u32 = u32::MAX;

/// A decoded GPU encoding must reach this PSNR against its source. BC7 and BC6H
/// on the synthetic gradients below reach far more; this only catches garbage.
const MIN_PSNR_DB: f64 = 30.0;

const SAMPLE_NAME: &str = "C:/mods/Mod/textures/armor/plate.dds";

fn metadata(format: DXGI_FORMAT, width: usize, height: usize, mip_levels: usize) -> TexMetadata {
    TexMetadata {
        width,
        height,
        depth: 1,
        array_size: 1,
        mip_levels,
        misc_flags: 0,
        misc_flags2: 0,
        format,
        dimension: TEX_DIMENSION_TEXTURE2D,
    }
}

/// The shipped SSE profile's Texture Target: BC7, three unwanted 16-bit
/// formats, and interface Textures compressed.
fn sse() -> TextureProfile {
    TextureProfile {
        format: DXGI_FORMAT_BC7_UNORM,
        unwanted_formats: [85, 86, 115].map(DXGI_FORMAT::from).to_vec(),
        compress_interface: true,
    }
}

fn necessary() -> TextureRequest {
    TextureRequest {
        necessary: true,
        ..TextureRequest::default()
    }
}

fn native(info: &TexMetadata, request: &TextureRequest) -> TexturePlan {
    plan(info, SAMPLE_NAME, TextureVariant::Native, &sse(), request)
}

/// A `size`×`size` single-mip Texture in `format`, filled with smooth gradients
/// in every channel, converted from RGBA8.
fn gradient(format: DXGI_FORMAT, size: usize) -> ScratchImage {
    let mut scratch = ScratchImage::default();
    scratch
        .initialize_2d(DXGI_FORMAT_R8G8B8A8_UNORM, size, size, 1, 1, CP_FLAGS_NONE)
        .unwrap();
    let row_pitch = scratch.images()[0].row_pitch;
    for (y, row) in scratch.pixels_mut().chunks_exact_mut(row_pitch).enumerate() {
        for (x, texel) in row.as_chunks_mut::<4>().0.iter_mut().take(size).enumerate() {
            let (x, y) = ((x * 255 / size) as u8, (y * 255 / size) as u8);
            *texel = [x, y, x / 2 + y / 2, 255 - x];
        }
    }
    if format == DXGI_FORMAT_R8G8B8A8_UNORM {
        return scratch;
    }
    scratch
        .convert(format, TEX_FILTER_DEFAULT, TEX_THRESHOLD_DEFAULT)
        .unwrap()
}

/// The PSNR, in decibels, of `encoded` decoded against `source`, both compared
/// as 32-bit floats so BC6H's half floats and BC7's bytes share one scale, with
/// a peak of 1.
fn psnr(source: &ScratchImage, encoded: &ScratchImage) -> f64 {
    let float = DXGI_FORMAT_R32G32B32A32_FLOAT;
    let decoded = encoded.decompress(float).unwrap();
    let source = if source.metadata().format == float {
        source.pixels().to_vec()
    } else {
        source
            .convert(float, TEX_FILTER_DEFAULT, TEX_THRESHOLD_DEFAULT)
            .unwrap()
            .pixels()
            .to_vec()
    };
    let as_floats = |bytes: &[u8]| -> Vec<f32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect()
    };
    let (expected, actual) = (as_floats(&source), as_floats(decoded.pixels()));
    assert_eq!(expected.len(), actual.len());
    // BC6H stores no alpha and decodes it as 1, so only colour is compared.
    let channels = if encoded.metadata().format == DXGI_FORMAT_BC6H_UF16 {
        3
    } else {
        4
    };
    let squared: f64 = expected
        .iter()
        .zip(&actual)
        .enumerate()
        .filter(|(index, _)| index % 4 < channels)
        .map(|(_, (&a, &b))| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    let mse = squared / (expected.len() / 4 * channels) as f64;
    10.0 * (1.0 / mse).log10()
}

/// Necessary optimization and compression only: no resize and no mipmaps, so
/// the only DirectXTex step is the compression under test.
fn compress_only() -> TextureRequest {
    TextureRequest {
        necessary: true,
        compress: true,
        mipmaps: false,
        target: None,
    }
}

/// Writes a fresh 64×64 RGBA8 `plain.dds` in a scratch directory named `name`.
fn plain_texture(name: &str) -> PathBuf {
    let path = scratch_dir(name).join("plain.dds");
    write_dds(&path, DXGI_FORMAT_R8G8B8A8_UNORM, 64);
    path
}

/// The DDS at `path` encoded to `format` by the CPU encoder, with the flags
/// CAO passes it: the reference a CPU-encoded Texture must match.
fn cpu_encoded(path: &Path, format: DXGI_FORMAT) -> ScratchImage {
    Texture::load(path, TextureVariant::Native)
        .unwrap()
        .image()
        .compress(format, TEX_COMPRESS_DEFAULT, TEX_THRESHOLD_DEFAULT)
        .unwrap()
}

/// Loads the DDS at `path`, optimizes it with `gpu`, and returns its pixels.
fn optimized_pixels(path: &Path, gpu: Option<&GpuDevice>) -> (DXGI_FORMAT, Vec<u8>) {
    let profile = TextureProfile {
        format: DXGI_FORMAT_BC7_UNORM,
        unwanted_formats: Vec::new(),
        compress_interface: true,
    };
    let mut texture = Texture::load(path, TextureVariant::Native).unwrap();
    assert!(texture.optimize(&profile, &compress_only(), gpu).unwrap());
    let format = texture.metadata().format;
    (format, texture.image().pixels().to_vec())
}

// ---------------------------------------------------------------------------
// Metadata comparison
// ---------------------------------------------------------------------------

/// A step result that differs in any compared field fails the step, even when
/// every other field matches.
#[test]
fn a_step_result_differing_in_any_compared_field_is_a_mismatch() {
    /// A compared field's name and a change to just that field.
    type Change = (&'static str, fn(&mut TexMetadata));
    let expected = metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 32, 7);
    let changes: [Change; 7] = [
        ("width", |info| info.width = 32),
        ("height", |info| info.height = 64),
        ("depth", |info| info.depth = 2),
        ("array size", |info| info.array_size = 6),
        ("misc flags", |info| {
            info.misc_flags = TEX_MISC_TEXTURECUBE.bits()
        }),
        ("format", |info| {
            info.format = DXGI_FORMAT::DXGI_FORMAT_B8G8R8A8_UNORM;
        }),
        ("dimension", |info| info.dimension = TEX_DIMENSION_TEXTURE3D),
    ];
    for (field, change) in changes {
        let mut produced = expected;
        change(&mut produced);
        let error = check_metadata("resize", &expected, &produced).unwrap_err();
        let TextureError::MetadataMismatch { step, detail } = &error else {
            panic!("{field}: {error}");
        };
        assert_eq!(*step, "resize");
        assert!(detail.starts_with(&format!("its {field} is")), "{detail}");
    }
}

/// The mip count (which a step is expected to change) and `misc_flags2`'s
/// alpha mode are not compared.
#[test]
fn the_mip_count_and_alpha_mode_are_not_compared() {
    let expected = metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 32, 7);
    let mut produced = expected;
    produced.mip_levels = 1;
    produced.misc_flags2 = TEX_ALPHA_MODE_OPAQUE.bits();
    check_metadata("mipmap", &expected, &produced).unwrap();
}

// ---------------------------------------------------------------------------
// Pure planning decisions
// ---------------------------------------------------------------------------

#[test]
fn a_texture_already_in_shape_needs_no_work() {
    let info = metadata(DXGI_FORMAT_BC7_UNORM, 256, 256, 9);
    let request = TextureRequest {
        necessary: true,
        compress: true,
        mipmaps: true,
        target: Some((512, 512)),
    };
    let decided = native(&info, &request);
    assert!(!decided.would_change(), "{decided:?}");
    assert_eq!((decided.width, decided.height), (256, 256));
}

#[test]
fn an_unwanted_format_is_compressed_only_when_necessary_optimization_is_on() {
    let info = metadata(DXGI_FORMAT_B5G6R5_UNORM, 64, 64, 7);
    assert!(native(&info, &necessary()).compress);
    assert!(!native(&info, &TextureRequest::default()).compress);
}

#[test]
fn a_tga_is_always_compressed_by_necessary_optimization() {
    let info = metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 64, 1);
    let decided = plan(
        &info,
        SAMPLE_NAME,
        TextureVariant::Convertible,
        &sse(),
        &necessary(),
    );
    assert!(decided.compress);
    let decided = native(&info, &necessary());
    assert!(!decided.compress, "the same pixels as a DDS are compatible");
}

#[test]
fn a_compressed_texture_that_is_not_a_power_of_two_is_incompatible() {
    let info = metadata(DXGI_FORMAT_BC1_UNORM, 12, 16, 1);
    assert!(native(&info, &necessary()).compress);
    let info = metadata(DXGI_FORMAT_BC1_UNORM, 16, 16, 1);
    assert!(!native(&info, &necessary()).compress);
}

#[test]
fn an_uncompressed_cubemap_without_alpha_is_incompatible() {
    let mut cubemap = metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 16, 16, 1);
    cubemap.array_size = 6;
    cubemap.misc_flags = TEX_MISC_TEXTURECUBE.bits();
    assert!(
        !native(&cubemap, &necessary()).compress,
        "alpha that is not declared opaque is compatible"
    );
    cubemap.misc_flags2 = TEX_ALPHA_MODE_OPAQUE.bits();
    assert!(native(&cubemap, &necessary()).compress);
}

#[test]
fn compression_needs_an_uncompressed_power_of_two_texture_of_at_least_4x4_in_another_format() {
    let compress = TextureRequest {
        compress: true,
        ..TextureRequest::default()
    };
    let cases = [
        (metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 64, 1), true),
        (metadata(DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 4, 4, 1), true),
        (metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 2, 64, 1), false),
        (metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 48, 64, 1), false),
        (metadata(DXGI_FORMAT_BC1_UNORM, 64, 64, 1), false),
    ];
    for (info, expected) in cases {
        assert_eq!(native(&info, &compress).compress, expected, "{info:?}");
    }
}

#[test]
fn interface_textures_are_left_uncompressed_and_unmipped_unless_the_profile_allows_them() {
    let info = metadata(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 64, 1);
    let request = TextureRequest {
        compress: true,
        mipmaps: true,
        ..TextureRequest::default()
    };
    let mut profile = sse();
    profile.compress_interface = false;
    // Matches "interface" anywhere in the full path, ignoring case.
    let name = "C:/mods/Mod/textures/InterFace/map.dds";
    let decided = plan(&info, name, TextureVariant::Native, &profile, &request);
    assert!(!decided.compress && !decided.mipmaps, "{decided:?}");

    let decided = plan(&info, name, TextureVariant::Native, &sse(), &request);
    assert!(decided.compress && decided.mipmaps, "{decided:?}");
}

#[test]
fn mipmaps_are_generated_when_the_chain_is_not_the_full_one() {
    let mipmaps = TextureRequest {
        mipmaps: true,
        ..TextureRequest::default()
    };
    // 64x32 has a full chain of 7 levels: 64, 32, 16, 8, 4, 2, 1.
    assert!(native(&metadata(DXGI_FORMAT_BC7_UNORM, 64, 32, 1), &mipmaps).mipmaps);
    assert!(!native(&metadata(DXGI_FORMAT_BC7_UNORM, 64, 32, 7), &mipmaps).mipmaps);
    assert!(!native(&metadata(DXGI_FORMAT_BC7_UNORM, 2, 2, 1), &mipmaps).mipmaps);
    assert!(!native(&metadata(DXGI_FORMAT_BC7_UNORM, 64, 32, 1), &necessary()).mipmaps);
}

#[test]
fn resizing_halves_both_sides_while_both_exceed_the_target() {
    let target = |width, height| TextureRequest {
        target: Some((width, height)),
        ..TextureRequest::default()
    };
    let info = metadata(DXGI_FORMAT_BC7_UNORM, 2048, 1024, 12);
    let decided = native(&info, &target(512, 512));
    assert!(decided.resize);
    assert_eq!((decided.width, decided.height), (1024, 512));

    let decided = native(&info, &target(4096, 512));
    assert!(
        !decided.resize,
        "one side within the target stops the halving"
    );
    assert_eq!((decided.width, decided.height), (2048, 1024));
}

// ---------------------------------------------------------------------------
// Texture loading
// ---------------------------------------------------------------------------

#[test]
fn a_typeless_dds_loads_as_its_unorm_equivalent() {
    let path = scratch_dir("load-typeless").join("typeless.dds");
    write_dds(&path, DXGI_FORMAT_R8G8B8A8_TYPELESS, 8);
    let texture = Texture::load(&path, TextureVariant::Native).unwrap();
    assert_eq!(texture.metadata().format, DXGI_FORMAT_R8G8B8A8_UNORM);
    assert_eq!(
        texture.image().metadata().format,
        DXGI_FORMAT_R8G8B8A8_UNORM
    );
}

#[test]
fn a_texture_path_longer_than_the_old_fixed_buffer_loads() {
    let mut path = scratch_dir("load-long-path");
    while path.as_os_str().len() <= 1100 {
        path.push("a-deliberately-long-folder-name-for-deep-mod-trees");
    }
    let path = path.join("deep.dds");
    write_dds(&path, DXGI_FORMAT_R8G8B8A8_UNORM, 4);

    let texture = Texture::load(&path, TextureVariant::Native).unwrap();

    assert_eq!(texture.metadata().width, 4);
}

#[test]
fn a_typeless_dds_without_a_unorm_equivalent_fails_to_load() {
    let path = scratch_dir("load-float-typeless").join("float.dds");
    write_dds(&path, DXGI_FORMAT_R32G32B32A32_TYPELESS, 4);
    let error = Texture::load(&path, TextureVariant::Native).err().unwrap();
    assert!(matches!(error, TextureError::Typeless(_)), "{error}");
}

#[test]
fn a_file_that_is_not_a_texture_fails_to_load_and_is_left_alone() {
    let root = scratch_dir("load-broken");
    write(&root, "broken.dds", b"not a texture");
    let error = Texture::load(&root.join("broken.dds"), TextureVariant::Native)
        .err()
        .unwrap();
    assert!(matches!(error, TextureError::Decode { .. }), "{error}");
    assert!(
        !error.is_unreadable(),
        "corrupt content is not a read failure"
    );
    assert_eq!(
        std::fs::read(root.join("broken.dds")).unwrap(),
        b"not a texture"
    );
}

/// A Texture another process holds open without sharing it cannot be read,
/// which says nothing about its content.
#[test]
fn a_texture_held_open_without_sharing_is_unreadable() {
    use std::os::windows::fs::OpenOptionsExt;

    let path = scratch_dir("load-locked").join("locked.dds");
    write_dds(&path, DXGI_FORMAT_R8G8B8A8_UNORM, 4);
    let _lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();

    let error = Texture::load(&path, TextureVariant::Native).err().unwrap();

    assert!(matches!(error, TextureError::Read(_)), "{error}");
    assert!(error.is_unreadable());
}

#[test]
fn a_tga_loads_as_a_convertible_texture() {
    let mut scratch = ScratchImage::default();
    scratch
        .initialize_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 8, 8, 1, 1, CP_FLAGS_NONE)
        .unwrap();
    let tga = scratch.images()[0]
        .save_tga(TGA_FLAGS_NONE, Some(scratch.metadata()))
        .unwrap();
    let root = scratch_dir("load-tga");
    write(&root, "source.tga", tga.buffer());

    let texture = Texture::load(&root.join("source.tga"), TextureVariant::Convertible).unwrap();

    assert_eq!(
        (texture.metadata().width, texture.metadata().height),
        (8, 8)
    );
}

// ---------------------------------------------------------------------------
// GPU BC6H/BC7 encoding and CPU fallback
// ---------------------------------------------------------------------------

/// Adapter 0 yields a D3D11 device (hardware GPU or Basic Render Driver).
#[test]
fn the_first_adapter_gives_a_device() {
    GpuDevice::create(0).unwrap();
}

/// Device creation fails on an adapter index the host does not have.
#[test]
fn an_adapter_the_host_does_not_have_gives_no_device() {
    let error = GpuDevice::create(MISSING_ADAPTER).err().unwrap();
    assert!(
        matches!(error, DeviceUnavailable::NoAdapter { adapter, .. } if adapter == MISSING_ADAPTER),
        "{error}"
    );
}

/// The DirectCompute encoder produces BC7 that decodes close to its source.
/// That it is a different encoder from the CPU one is pinned by
/// `a_texture_with_a_device_is_compressed_to_bc7_on_the_gpu`.
#[test]
fn bc7_is_encoded_on_the_gpu() {
    let gpu = GpuDevice::create(0).unwrap();
    let source = gradient(DXGI_FORMAT_R8G8B8A8_UNORM, 64);

    let encoded = gpu.compress(&source, DXGI_FORMAT_BC7_UNORM).unwrap();

    assert_eq!(encoded.metadata().format, DXGI_FORMAT_BC7_UNORM);
    let quality = psnr(&source, &encoded);
    assert!(
        quality >= MIN_PSNR_DB,
        "GPU BC7 reached only {quality:.1} dB"
    );
}

/// BC6H, from a float source, goes through the same DirectCompute encoder.
#[test]
fn bc6h_is_encoded_on_the_gpu() {
    let gpu = GpuDevice::create(0).unwrap();
    let source = gradient(DXGI_FORMAT_R32G32B32A32_FLOAT, 64);

    let encoded = gpu.compress(&source, DXGI_FORMAT_BC6H_UF16).unwrap();

    assert_eq!(encoded.metadata().format, DXGI_FORMAT_BC6H_UF16);
    let quality = psnr(&source, &encoded);
    assert!(
        quality >= MIN_PSNR_DB,
        "GPU BC6H reached only {quality:.1} dB"
    );
}

/// The DirectCompute encoder handles only BC6H and BC7; DirectXTex refuses
/// any other target rather than encoding it.
#[test]
fn the_gpu_encoder_refuses_other_block_formats() {
    let gpu = GpuDevice::create(0).unwrap();
    let source = gradient(DXGI_FORMAT_R8G8B8A8_UNORM, 16);

    assert!(gpu.compress(&source, DXGI_FORMAT_BC1_UNORM).is_err());
}

/// A Texture compressed to BC7 with a device gets exactly the DirectCompute
/// encoder's bytes, not the CPU encoder's.
#[test]
fn a_texture_with_a_device_is_compressed_to_bc7_on_the_gpu() {
    let path = plain_texture("gpu-bc7-texture");
    let gpu = GpuDevice::create(0).unwrap();
    let source = Texture::load(&path, TextureVariant::Native).unwrap();
    let on_gpu = gpu.compress(source.image(), DXGI_FORMAT_BC7_UNORM).unwrap();
    let on_cpu = cpu_encoded(&path, DXGI_FORMAT_BC7_UNORM);
    // The GPU encoder uses three-subset BC7 modes while the CPU encoder uses
    // default flags, so the two encoders' bytes differ.
    assert_ne!(on_gpu.pixels(), on_cpu.pixels(), "the encoders must differ");

    let (format, pixels) = optimized_pixels(&path, Some(&gpu));

    assert_eq!(format, DXGI_FORMAT_BC7_UNORM);
    assert_eq!(pixels, on_gpu.pixels());
}

/// With device creation forced to fail, BC7 falls back to the CPU encoder and
/// the Texture gets exactly its bytes.
#[test]
fn a_texture_without_a_device_is_compressed_to_bc7_on_the_cpu() {
    let path = plain_texture("cpu-bc7-texture");
    let gpu = GpuDevice::create(MISSING_ADAPTER).ok();
    assert!(gpu.is_none());
    let on_cpu = cpu_encoded(&path, DXGI_FORMAT_BC7_UNORM);

    let (format, pixels) = optimized_pixels(&path, gpu.as_ref());

    assert_eq!(format, DXGI_FORMAT_BC7_UNORM);
    assert_eq!(pixels, on_cpu.pixels());
}

/// Formats other than BC6H and BC7 stay on the CPU even with a device, so
/// their output does not depend on the host's GPU.
#[test]
fn other_block_formats_stay_on_the_cpu_with_a_device() {
    let path = plain_texture("gpu-bc1-texture");
    let gpu = GpuDevice::create(0).unwrap();
    let on_cpu = cpu_encoded(&path, DXGI_FORMAT_BC1_UNORM);
    let mut texture = Texture::load(&path, TextureVariant::Native).unwrap();
    let profile = TextureProfile {
        format: DXGI_FORMAT_BC1_UNORM,
        unwanted_formats: Vec::new(),
        compress_interface: true,
    };

    assert!(
        texture
            .optimize(&profile, &compress_only(), Some(&gpu))
            .unwrap()
    );

    assert_eq!(texture.metadata().format, DXGI_FORMAT_BC1_UNORM);
    assert_eq!(texture.image().pixels(), on_cpu.pixels());
}

/// Spec (#495): an SSE Apply encodes BC7 with the Run Worker's D3D11 device.
/// The published Texture holds exactly the DirectCompute encoder's bytes, so
/// the backend created a device on the worker and sent BC7 to it.
#[test]
fn an_sse_apply_encodes_bc7_on_the_gpu() {
    let _serial = serial();
    let app = app_dir("apply-sse-gpu-bc7");
    let mod_root = app.join("mods").join("Mod");
    let path = mod_root.join("textures/plain.dds");
    write_dds(&path, DXGI_FORMAT_R8G8B8A8_UNORM, 64);
    let bytes = std::fs::read(&path).unwrap();
    let source = ScratchImage::load_dds(&bytes, DDS_FLAGS_NONE, None, None).unwrap();
    let on_gpu = GpuDevice::create(0)
        .unwrap()
        .compress(&source, DXGI_FORMAT_BC7_UNORM)
        .unwrap();
    let mut options = profile_options(&app, "SSE");
    options.dry_run = false;
    options.user_path = mod_root.to_string_lossy().into_owned();
    options.textures_necessary = true;
    options.textures_compress = true;
    options.textures_mipmaps = false;
    options.textures_resize_ratio = false;
    options.textures_resize_size = false;
    options.meshes_optimization_level = 0;
    options.meshes_resave = false;
    options.animations_optimization = false;
    options.bsa_extract = false;
    options.bsa_create = false;

    let result = start_and_wait(&run_service(&app), "SSE", &options);

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.asset_attempts()
    );
    let published = std::fs::read(&path).unwrap();
    let published = ScratchImage::load_dds(&published, DDS_FLAGS_NONE, None, None).unwrap();
    assert_eq!(published.metadata().format, DXGI_FORMAT_BC7_UNORM);
    assert_eq!(published.pixels(), on_gpu.pixels());
}
