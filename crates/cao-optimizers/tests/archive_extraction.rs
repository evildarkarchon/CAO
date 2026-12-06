//! End-to-end Archive extraction through the production wiring (#497):
//! whole Apply runs over real Archives, Loose Asset precedence, source backup
//! or removal, extract-then-pack runs, and FO4 DX10 cubemaps.

mod common;

use std::path::Path;

use cao_archive::write_archive;
use cao_archive_rules::{ArchiveData, ArchiveRules, ArchiveType, Game};
use cao_core::execution::MutationState;
use cao_core::run::RunOutcome;
use cao_optimizers::composition::run_service;
use cao_profiles::Options;
use cao_winfs::canonical;
use common::{app_dir, profile_options, serial, start_and_wait, write};
use directxtex::{
    CP_FLAGS_NONE, DDS_FLAGS_NONE, DXGI_FORMAT, DXGI_FORMAT_BC1_UNORM_SRGB, DXGI_FORMAT_BC6H_UF16,
    DXGI_FORMAT_BC7_UNORM, ScratchImage, TexMetadata,
};

/// Writes an Archive of `game`'s `archive_type` at `out` holding `files`,
/// each a game path with its bytes, packed from a scratch folder beside
/// `out`'s directory, as Archive creation packs a Mod Root.
fn write_test_archive(
    out: &Path,
    game: Game,
    archive_type: ArchiveType,
    compress: bool,
    files: &[(&str, Vec<u8>)],
) {
    let input = out
        .parent()
        .unwrap()
        .with_file_name(format!("input-{}", out.file_name().unwrap().display()));
    // A missing folder is the expected case.
    let _ = std::fs::remove_dir_all(&input);
    let mut data = ArchiveData::new(&ArchiveRules::get(game), archive_type);
    for (game_path, bytes) in files {
        write(&input, game_path, bytes);
        assert!(data.add_file(input.join(game_path), bytes.len() as u64));
    }
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    write_archive(compress, &data, &input, out).unwrap();
}

/// Apply options over `mod_root` under `profile` with Archive extraction as
/// the only work.
fn apply_extraction(app: &Path, profile: &str, mod_root: &Path, delete_backup: bool) -> Options {
    let mut options = profile_options(app, profile);
    options.dry_run = false;
    options.user_path = mod_root.to_string_lossy().into_owned();
    options.textures_necessary = false;
    options.textures_compress = false;
    options.textures_mipmaps = false;
    options.textures_resize_ratio = false;
    options.textures_resize_size = false;
    options.meshes_optimization_level = 0;
    options.meshes_resave = false;
    options.animations_optimization = false;
    options.bsa_extract = true;
    options.bsa_create = false;
    options.bsa_delete_backup = delete_backup;
    options
}

/// Rust-only, through the production wiring: an SSE Apply run extracts an
/// enabled BSA into the Effective Asset Tree, keeps the Loose Asset that
/// shadows one entry, then backs the source up as `.bak` or deletes it,
/// straight after extraction.
#[test]
fn an_sse_apply_extracts_a_bsa_then_backs_up_or_deletes_its_source() {
    let _serial = serial();
    for delete_backup in [false, true] {
        let app = app_dir(&format!("extract-sse-{delete_backup}"));
        let mod_root = app.join("mods").join("Mod");
        write(&mod_root, "textures/shared.dds", b"loose bytes");
        let archive = mod_root.join("Mod.bsa");
        write_test_archive(
            &archive,
            Game::Sse,
            ArchiveType::Standard,
            true,
            &[
                ("textures/shared.dds", b"archived texture".to_vec()),
                ("meshes/armor/cuirass.nif", b"archived mesh".repeat(40)),
            ],
        );

        let options = apply_extraction(&app, "SSE", &mod_root, delete_backup);
        let result = start_and_wait(&run_service(&app), "SSE", &options);

        assert_eq!(
            result.outcome(),
            RunOutcome::Succeeded,
            "{:?}",
            result.failures()
        );
        let attempts = result.archive_extraction_attempts();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].outcome.mutation(), MutationState::Committed);
        assert_eq!(
            std::fs::read(mod_root.join("textures/shared.dds")).unwrap(),
            b"loose bytes",
            "a Loose Asset outranks the Archive"
        );
        assert_eq!(
            std::fs::read(mod_root.join("meshes/armor/cuirass.nif")).unwrap(),
            b"archived mesh".repeat(40)
        );
        assert!(!archive.exists());
        assert_eq!(mod_root.join("Mod.bsa.bak").exists(), !delete_backup);
    }
}

/// Rust-only, through the production wiring: an SSE Apply run extracts a BSA,
/// deletes its source, then packs what extraction published, with the Loose
/// Assets, into a new Archive at the source's own name.
///
/// Extraction and packing see the same Archive state: the reader that held
/// the source mapped while extracting had released it, so the source could be
/// deleted and its name reused, and Archive Finalization's check that the new
/// Archive is listable read the new Archive rather than the old one. One
/// reader served the whole run.
#[test]
fn an_sse_apply_packs_what_it_extracted_into_an_archive_at_the_sources_name() {
    let _serial = serial();
    let app = app_dir("extract-then-pack-sse");
    let mod_root = app.join("mods").join("Mod");
    write(&mod_root, "meshes/loose.nif", &b"loose mesh".repeat(30));
    let mod_root = canonical(&mod_root).unwrap();
    let archive = mod_root.join("Mod.bsa");
    let archived_mesh = b"archived mesh".repeat(40);
    write_test_archive(
        &archive,
        Game::Sse,
        ArchiveType::Standard,
        true,
        &[("meshes/armor/cuirass.nif", archived_mesh.clone())],
    );

    let mut options = apply_extraction(&app, "SSE", &mod_root, true);
    options.bsa_create = true;
    let result = start_and_wait(&run_service(&app), "SSE", &options);

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    let [extraction] = result.archive_extraction_attempts() else {
        panic!("one extraction attempt");
    };
    assert_eq!(extraction.outcome.mutation(), MutationState::Committed);
    let finalization = result.archive_finalization().unwrap();
    assert_eq!(finalization.failure, None);
    let [packing] = finalization.attempts.as_slice() else {
        panic!("one packed Archive: {finalization:?}");
    };
    assert!(packing.succeeded(), "{:?}", packing.outcome);
    assert_eq!(packing.archive_path, archive, "the source's name is reused");
    let read = cao_archive::ReadArchive::open(&archive).unwrap().unwrap();
    let mut packed: Vec<_> = read
        .archived_assets()
        .unwrap()
        .into_iter()
        .map(|asset| (asset.name.to_lowercase(), asset.size))
        .collect();
    packed.sort();
    assert_eq!(
        packed,
        [
            (
                r"meshes\armor\cuirass.nif".to_owned(),
                archived_mesh.len() as u64
            ),
            (r"meshes\loose.nif".to_owned(), 300),
        ]
    );
    assert!(
        !mod_root.join("meshes").exists(),
        "packed sources are pruned"
    );
}

/// A cubemap of 16×16 faces with one mip, in `format`, filled with seeded
/// bytes: extraction copies blocks and never decodes them.
fn cubemap_dds(format: DXGI_FORMAT) -> Vec<u8> {
    let mut scratch = ScratchImage::default();
    scratch
        .initialize_cube(format, 16, 16, 1, 1, CP_FLAGS_NONE)
        .unwrap();
    for (index, byte) in scratch.pixels_mut().iter_mut().enumerate() {
        *byte = (index * 13 + 5) as u8;
    }
    scratch.save_dds(DDS_FLAGS_NONE).unwrap().buffer().to_vec()
}

/// The metadata and pixel bytes of a DDS file.
fn load_dds(path: &Path) -> (TexMetadata, Vec<u8>) {
    let bytes = std::fs::read(path).unwrap();
    let mut info = TexMetadata::default();
    let image = ScratchImage::load_dds(&bytes, DDS_FLAGS_NONE, Some(&mut info), None).unwrap();
    (info, image.pixels().to_vec())
}

/// **Deviation 7:** FO4 DX10 cubemaps in BC7, BC6H and sRGB formats, which
/// only the DX10 DDS header can describe, extract successfully with every
/// face intact. A Main BA2 extracts beside the Textures BA2 in the same run.
#[test]
fn deviation_7_fo4_dx10_cubemaps_in_bc7_bc6h_and_srgb_extract() {
    let _serial = serial();
    let app = app_dir("extract-fo4-cubemaps");
    let mod_root = app.join("mods").join("Mod");
    let cubemaps = [
        ("textures/sky/bc7.dds", DXGI_FORMAT_BC7_UNORM),
        ("textures/sky/bc6h.dds", DXGI_FORMAT_BC6H_UF16),
        ("textures/sky/srgb.dds", DXGI_FORMAT_BC1_UNORM_SRGB),
    ];
    let sources: Vec<(&str, Vec<u8>)> = cubemaps
        .iter()
        .map(|(game_path, format)| (*game_path, cubemap_dds(*format)))
        .collect();
    write_test_archive(
        &mod_root.join("Mod - Textures.ba2"),
        Game::Fo4,
        ArchiveType::Textures,
        true,
        &sources,
    );
    write_test_archive(
        &mod_root.join("Mod - Main.ba2"),
        Game::Fo4,
        ArchiveType::Standard,
        true,
        &[("scripts/quest.pex", b"compiled script".repeat(20))],
    );

    let options = apply_extraction(&app, "FO4", &mod_root, true);
    let result = start_and_wait(&run_service(&app), "FO4", &options);

    assert_eq!(
        result.outcome(),
        RunOutcome::Succeeded,
        "{:?}",
        result.failures()
    );
    assert_eq!(result.archive_extraction_attempts().len(), 2);
    for ((game_path, format), (_, source)) in cubemaps.iter().zip(&sources) {
        let (info, pixels) = load_dds(&mod_root.join(game_path));
        assert!(info.is_cubemap(), "{game_path}");
        assert_eq!((info.format, info.array_size), (*format, 6), "{game_path}");
        let expected = {
            let image = ScratchImage::load_dds(source, DDS_FLAGS_NONE, None, None).unwrap();
            image.pixels().to_vec()
        };
        assert!(pixels == expected, "{game_path}: faces differ");
    }
    assert_eq!(
        std::fs::read(mod_root.join("scripts/quest.pex")).unwrap(),
        b"compiled script".repeat(20)
    );
    assert!(!mod_root.join("Mod - Textures.ba2").exists());
    assert!(!mod_root.join("Mod - Main.ba2").exists());
}
