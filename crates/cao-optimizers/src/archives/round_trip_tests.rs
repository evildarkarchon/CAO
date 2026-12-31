//! Container round-trip, cancellation, and Windows-1252 Archived Asset name
//! tests across [`ArchiveFileReader`] and [`ArchiveFileWriter`].
//!
//! Container headers, compression flags, and FO4 DX10 mip chunking are
//! inspected directly with `ba2`; listing and extraction are driven through
//! [`ArchiveFileReader`] against the source files.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ba2::prelude::*;
use ba2::{fo4, tes4};
use cao_archive_rules::{
    ArchiveData, ArchiveRules, ArchiveType, Game, MergeSettings, PackSource, SplitArchives,
};
use cao_core::Error;
use cao_core::run::{ArchiveReader, ArchiveWriter};
use directxtex::{CP_FLAGS_NONE, DDS_FLAGS_NONE, DXGI_FORMAT_BC1_UNORM, ScratchImage};

use super::{ArchiveFileReader, ArchiveFileWriter};
use crate::test_support::{scratch_dir, write};

const MESH: &str = r"meshes\Armor\Cuirass.nif";
const SCRIPT: &str = r"scripts\source\Quest.psc";
const SOUND: &str = r"sound\Hit.wav";
const TEXTURE: &str = r"textures\Armor\Cuirass.dds";

/// "café.dds" as Windows-1252 stores it: 0xE9 alone is not UTF-8.
const WINDOWS_1252_FILE: &[u8] = b"caf\xE9.dds";
/// "Rüstung" as Windows-1252 stores it, for a TES4 directory.
const WINDOWS_1252_DIRECTORY: &[u8] = b"textures\\r\xFCstung";

/// A fresh output path in this test's scratch directory.
fn archive_output(name: &str) -> PathBuf {
    scratch_dir(name).join(format!("{name}.archive"))
}

/// Writes `bytes` at `root/relative` and returns the written file's path.
fn write_file(root: &Path, relative: &str, bytes: &[u8]) -> PathBuf {
    write(root, relative, bytes);
    root.join(relative)
}

/// A 1024x1024 BC1 texture with a full mip chain: large enough that FO4 splits
/// it into three DX10 chunks at the 512x512 pitch.
fn texture_bytes() -> Vec<u8> {
    let mut scratch = ScratchImage::default();
    scratch
        .initialize_2d(DXGI_FORMAT_BC1_UNORM, 1024, 1024, 1, 11, CP_FLAGS_NONE)
        .unwrap();
    for (index, byte) in scratch.pixels_mut().iter_mut().enumerate() {
        *byte = (index * 7) as u8;
    }
    scratch.save_dds(DDS_FLAGS_NONE).unwrap().buffer().to_vec()
}

/// A Mod Root holding Standard, Incompressible and Texture files.
fn mod_root(name: &str) -> PathBuf {
    let root = scratch_dir(name).join("Example");
    // Repetitive bytes, so compression visibly shrinks them.
    write(&root, MESH, &b"NiTriShape ".repeat(500));
    write(&root, SCRIPT, &b"pex script ".repeat(50));
    write(&root, SOUND, &b"RIFF wave ".repeat(300));
    write(&root, TEXTURE, &texture_bytes());
    root
}

/// Splits everything under `root` into Archives without merging.
fn plan(root: &Path, rules: &ArchiveRules) -> Vec<ArchiveData> {
    let sources = [MESH, SCRIPT, SOUND, TEXTURE]
        .into_iter()
        .map(|relative| {
            let path = root.join(relative);
            let size = std::fs::metadata(&path).unwrap().len();
            PackSource { path, size }
        })
        .collect();
    SplitArchives::split(root, sources, rules)
        .unwrap()
        .merge(MergeSettings::default())
}

/// Writes one planned Archive to `out` through [`ArchiveFileWriter`], flushing
/// and closing the file handle before returning.
fn write_archive_to_file(compress: bool, archive: &ArchiveData, root: &Path, out: &Path) {
    let mut handle = BufWriter::new(File::create(out).unwrap());
    ArchiveFileWriter
        .write(archive, compress, root, out, &mut handle, &|| false)
        .unwrap();
    handle.flush().unwrap();
}

/// Writes each planned Archive next to `root` and returns the written paths.
fn write_all(
    root: &Path,
    archives: &[ArchiveData],
    rules: &ArchiveRules,
    compress: bool,
) -> Vec<PathBuf> {
    archives
        .iter()
        .enumerate()
        .map(|(index, archive)| {
            let out = root.with_file_name(format!("Example{index}{}", rules.extension));
            write_archive_to_file(compress, archive, root, &out);
            out
        })
        .collect()
}

/// Asserts every entry of `archive` extracts through [`ArchiveFileReader`] to
/// the bytes of the matching file under `root`, and returns the entry names
/// sorted (entries come in hash order).
fn assert_round_trips(archive: &Path, root: &Path) -> Vec<String> {
    let is_dx10 =
        fo4::Archive::read(archive).is_ok_and(|(_, options)| options.format() == fo4::Format::DX10);
    let reader = ArchiveFileReader::default();
    let entries = reader.list_entries(archive).unwrap();
    for entry in &entries {
        let mut extracted = Vec::new();
        reader
            .extract_entry(archive, &entry.name, &mut extracted)
            .unwrap();
        let source = std::fs::read(root.join(&entry.name)).unwrap();
        if entry.name.ends_with(".dds") && is_dx10 {
            // DX10 rebuilds the DDS header, so compare what the texture decodes to.
            assert_same_texture(&extracted, &source);
        } else {
            assert!(
                extracted == source,
                "{} differs after extraction",
                entry.name
            );
        }
    }
    reader.release();
    let mut names: Vec<_> = entries.into_iter().map(|entry| entry.name).collect();
    names.sort();
    names
}

fn assert_same_texture(actual: &[u8], expected: &[u8]) {
    let actual = ScratchImage::load_dds(actual, DDS_FLAGS_NONE, None, None).unwrap();
    let expected = ScratchImage::load_dds(expected, DDS_FLAGS_NONE, None, None).unwrap();
    let (a, e) = (actual.metadata(), expected.metadata());
    assert_eq!(
        (a.width, a.height, a.mip_levels, a.format),
        (e.width, e.height, e.mip_levels, e.format)
    );
    assert!(
        actual.pixels() == expected.pixels(),
        "texture pixels differ"
    );
}

/// The version, flags, and archive types of a TES4 archive, read with `ba2`.
fn tes4_header(path: &Path) -> (tes4::Version, tes4::ArchiveFlags, tes4::ArchiveTypes) {
    let (_, options) = tes4::Archive::read(path).unwrap();
    (options.version(), options.flags(), options.types())
}

/// `len` bytes no compressor can shrink: an xorshift stream seeded by `seed`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// A Mod Root of many small Standard and Incompressible files under long
/// names in several folders, mostly noise that compression only grows, plus
/// some repetitive files compression shrinks. Returns the root and its sources.
fn crowded_mod_root(name: &str) -> (PathBuf, Vec<PackSource>) {
    let root = scratch_dir(name).join("Example");
    let mut relatives = Vec::new();
    for folder in 0..4 {
        for file in 0..12 {
            let relative = format!(
                r"meshes\Long Folder Name Number {folder}\Long File Name Number {file}.nif"
            );
            write(&root, &relative, &noise(folder * 100 + file, 150));
            relatives.push(relative);
        }
    }
    for file in 0..6 {
        let relative = format!(r"meshes\Repetitive\Repetitive File {file}.nif");
        write(&root, &relative, &b"NiTriShape ".repeat(40));
        relatives.push(relative);
    }
    for file in 0..8 {
        let relative = format!(r"sound\Long Sound Folder\Long Sound File {file}.wav");
        write(&root, &relative, &noise(1000 + file, 150));
        relatives.push(relative);
    }
    let sources = relatives
        .into_iter()
        .map(|relative| {
            let path = root.join(relative);
            let size = std::fs::metadata(&path).unwrap().len();
            PackSource { path, size }
        })
        .collect();
    (root, sources)
}

#[test]
fn a_bsa_never_exceeds_its_games_size_cap_whatever_its_names_or_data() {
    // A 2 KiB cap stands in for the 2 GiB one: the source bytes alone fit it,
    // but the header, folder and file records, names, and compression that
    // grows noise would each take an Archive past it.
    for game in [Game::Tes5, Game::Sse] {
        for compress in [false, true] {
            let label = format!("size_cap_{game:?}_{compress}");
            let (root, sources) = crowded_mod_root(&label);
            let rules = ArchiveRules::for_test(game, 2048, Some(2048));
            let archives =
                SplitArchives::split(&root, sources, &rules)
                    .unwrap()
                    .merge(MergeSettings {
                        textures: true,
                        incompressible: true,
                    });
            assert!(
                archives.len() > 1,
                "{label}: the files need several Archives"
            );

            for (out, archive) in write_all(&root, &archives, &rules, compress)
                .iter()
                .zip(&archives)
            {
                let len = std::fs::metadata(out).unwrap().len();
                assert!(len <= 2048, "{label}: {} is {len} bytes", out.display());
                assert_eq!(
                    assert_round_trips(out, &root).len(),
                    archive.files().len(),
                    "{label}"
                );
            }
        }
    }
}

#[test]
fn a_compressed_bsa_stores_a_file_compression_would_grow_as_it_is() {
    // The per-file toggle keeps noise uncompressed in a compressed Archive, so
    // no file takes more room than its source; repetitive files still shrink.
    for game in [Game::Tes5, Game::Sse] {
        let root = scratch_dir(&format!("compress_or_store_{game:?}")).join("Example");
        let noisy = write_file(&root, r"meshes\Noise.nif", &noise(7, 4096));
        let repetitive = write_file(&root, r"meshes\Repetitive.nif", &b"NiTriShape ".repeat(400));
        let sources = [noisy, repetitive]
            .into_iter()
            .map(|path| {
                let size = std::fs::metadata(&path).unwrap().len();
                PackSource { path, size }
            })
            .collect();
        let rules = ArchiveRules::get(game);
        let archives = SplitArchives::split(&root, sources, &rules)
            .unwrap()
            .merge(MergeSettings::default());
        let [out] = &write_all(&root, &archives, &rules, true)[..] else {
            panic!("{game:?}: one Archive");
        };

        let (archive, options) = tes4::Archive::read(out.as_path()).unwrap();
        assert!(options.flags().compressed(), "{game:?}");
        let mut stored: Vec<(String, bool)> = archive
            .iter()
            .flat_map(|(_, directory)| {
                directory
                    .iter()
                    .map(|(key, file)| (key.name().to_string(), file.is_compressed()))
            })
            .collect();
        stored.sort();
        assert_eq!(
            stored,
            [
                ("noise.nif".to_owned(), false),
                ("repetitive.nif".to_owned(), true)
            ],
            "{game:?}"
        );
        drop(archive);
        assert_round_trips(out, &root);
    }
}

#[test]
fn tes5_archives_are_v104_bsas_that_round_trip() {
    let root = mod_root("round_trip_tes5");
    let rules = ArchiveRules::get(Game::Tes5);
    let archives = plan(&root, &rules);
    let types: Vec<_> = archives.iter().map(ArchiveData::archive_type).collect();
    assert_eq!(
        types,
        [
            ArchiveType::Standard,
            ArchiveType::Incompressible,
            ArchiveType::Textures
        ]
    );
    let written = write_all(&root, &archives, &rules, true);

    let uncompressed_flags =
        tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS;
    let compressed_flags = uncompressed_flags | tes4::ArchiveFlags::COMPRESSED;

    // Directory and file strings, plus COMPRESSED except for the
    // Incompressible Archive, which is never compressed.
    assert_eq!(
        tes4_header(&written[0]),
        (
            tes4::Version::v104,
            compressed_flags,
            tes4::ArchiveTypes::empty(),
        )
    );
    assert_eq!(
        tes4_header(&written[1]),
        (
            tes4::Version::v104,
            uncompressed_flags,
            tes4::ArchiveTypes::empty(),
        )
    );
    assert_eq!(
        tes4_header(&written[2]),
        (
            tes4::Version::v104,
            compressed_flags,
            tes4::ArchiveTypes::empty(),
        )
    );

    // Names are stored lowercase with backslashes.
    assert_eq!(
        assert_round_trips(&written[0], &root),
        [r"meshes\armor\cuirass.nif", r"scripts\source\quest.psc"]
    );
    assert_eq!(assert_round_trips(&written[1], &root), [r"sound\hit.wav"]);
    assert_eq!(
        assert_round_trips(&written[2], &root),
        [r"textures\armor\cuirass.dds"]
    );
}

#[test]
fn sse_archives_are_v105_bsas_that_round_trip() {
    let root = mod_root("round_trip_sse");
    let rules = ArchiveRules::get(Game::Sse);
    let written = write_all(&root, &plan(&root, &rules), &rules, true);
    assert_eq!(written.len(), 3);
    let uncompressed_flags =
        tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS;
    let compressed_flags = uncompressed_flags | tes4::ArchiveFlags::COMPRESSED;
    assert_eq!(
        tes4_header(&written[0]),
        (
            tes4::Version::v105,
            compressed_flags,
            tes4::ArchiveTypes::empty(),
        )
    );
    assert_eq!(
        tes4_header(&written[1]),
        (
            tes4::Version::v105,
            uncompressed_flags,
            tes4::ArchiveTypes::empty(),
        )
    );
    assert_eq!(
        tes4_header(&written[2]),
        (
            tes4::Version::v105,
            compressed_flags,
            tes4::ArchiveTypes::empty(),
        )
    );
    for archive in &written {
        assert_round_trips(archive, &root);
    }

    let (bsa, options) = tes4::Archive::read(written[0].as_path()).unwrap();
    assert_eq!(options.version(), tes4::Version::v105);
    assert_eq!(options.flags(), compressed_flags);
    assert_eq!(options.types(), tes4::ArchiveTypes::empty());
    assert!(
        bsa.iter()
            .flat_map(|(_, directory)| directory.iter())
            .all(|(_, file)| file.is_compressed())
    );
    drop(bsa);

    // Inventory sizes are the decompressed sizes.
    let entries = ArchiveFileReader::default()
        .list_entries(&written[0])
        .unwrap();
    let mesh = entries
        .iter()
        .find(|entry| entry.name == r"meshes\armor\cuirass.nif")
        .unwrap();
    assert_eq!(mesh.decompressed_size, 11 * 500);
}

#[test]
fn uncompressed_bsas_leave_the_compressed_flag_off() {
    let root = mod_root("round_trip_sse_uncompressed");
    let rules = ArchiveRules::get(Game::Sse);
    let written = write_all(&root, &plan(&root, &rules), &rules, false);
    let uncompressed_flags =
        tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS;
    for archive in &written {
        assert_eq!(
            tes4_header(archive),
            (
                tes4::Version::v105,
                uncompressed_flags,
                tes4::ArchiveTypes::empty(),
            )
        );
        let (bsa, _) = tes4::Archive::read(archive.as_path()).unwrap();
        assert!(
            bsa.iter()
                .flat_map(|(_, directory)| directory.iter())
                .all(|(_, file)| !file.is_compressed())
        );
        drop(bsa);
        assert_round_trips(archive, &root);
    }
}

#[test]
fn fo4_archives_are_gnrl_and_dx10_ba2s_with_name_tables_that_round_trip() {
    let root = mod_root("round_trip_fo4");
    let rules = ArchiveRules::get(Game::Fo4);
    let written = write_all(&root, &plan(&root, &rules), &rules, true);
    assert_eq!(written.len(), 3);

    let formats: Vec<_> = written
        .iter()
        .map(|path| {
            let (_, options) = fo4::Archive::read(path.as_path()).unwrap();
            assert!(options.strings(), "{} has no name table", path.display());
            assert_eq!(options.version(), fo4::Version::v1);
            options.format()
        })
        .collect();
    use fo4::Format::{DX10, GNRL};
    assert_eq!(formats, [GNRL, GNRL, DX10]);

    // FO4 names are kept as written, so they come back with backslashes.
    assert_eq!(
        assert_round_trips(&written[0], &root),
        [r"meshes\armor\cuirass.nif", r"scripts\source\quest.psc"]
    );
    assert_eq!(assert_round_trips(&written[1], &root), [r"sound\hit.wav"]);
    assert_eq!(
        assert_round_trips(&written[2], &root),
        [r"textures\armor\cuirass.dds"]
    );
}

#[test]
fn an_fo4_dx10_textures_ba2_is_always_compressed() {
    let root = mod_root("round_trip_fo4_dx10_compressed");
    let rules = ArchiveRules::get(Game::Fo4);
    // Compression off: GNRL Archives stay uncompressed, DX10 does not.
    let written = write_all(&root, &plan(&root, &rules), &rules, false);

    let (main, main_options) = fo4::Archive::read(written[0].as_path()).unwrap();
    assert_eq!(main_options.format(), fo4::Format::GNRL);
    assert!(!main.is_empty());
    assert!(
        main.iter()
            .flat_map(|(_, file)| file.iter())
            .all(|chunk| !chunk.is_compressed())
    );
    assert!(
        main.iter()
            .flat_map(|(_, file)| file.iter())
            .all(|chunk| chunk.mips.is_none()),
        "GNRL chunks carry no mips"
    );
    drop(main);

    let (textures, texture_options) = fo4::Archive::read(written[2].as_path()).unwrap();
    assert_eq!(texture_options.format(), fo4::Format::DX10);
    assert_eq!(textures.len(), 1);
    let (_, texture_file) = textures.iter().next().unwrap();
    // 1024x1024 BC1 mips 0 and 1 each fill a 512x512 chunk; the rest share one.
    assert_eq!(texture_file.len(), 3);
    assert!(texture_file.iter().all(|chunk| chunk.is_compressed()));
    let mip_ranges: Vec<_> = texture_file
        .iter()
        .filter_map(|chunk| chunk.mips.clone())
        .collect();
    assert_eq!(mip_ranges, [0..=0, 1..=1, 2..=10]);
    drop(textures);

    // Inventory counts the pixel data plus a 148-byte DDS header; the source
    // has a 128-byte legacy header.
    let entries = ArchiveFileReader::default()
        .list_entries(&written[2])
        .unwrap();
    assert_eq!(entries.len(), 1);
    let source_len = std::fs::metadata(root.join(TEXTURE)).unwrap().len();
    assert_eq!(entries[0].decompressed_size, source_len - 128 + 148);
    assert_round_trips(&written[2], &root);
}

#[test]
fn nothing_is_written_for_an_empty_archive() {
    let dir = scratch_dir("round_trip_empty");
    let empty = ArchiveData::new(&ArchiveRules::get(Game::Sse), ArchiveType::Standard);
    let out = dir.join("Empty.bsa");
    let mut written = Vec::new();
    ArchiveFileWriter
        .write(&empty, true, &dir, &out, &mut written, &|| false)
        .unwrap();
    assert!(written.is_empty());
}

/// Cancelling before reading stops [`ArchiveFileWriter::write`] before any
/// source file is opened, returns [`Error::Cancelled`], and writes zero bytes
/// for both BSA and BA2 containers.
#[test]
fn cancelling_before_reading_stops_archive_writing_with_zero_bytes() {
    for (game, archive_name) in [(Game::Sse, "mod.bsa"), (Game::Fo4, "mod - Main.ba2")] {
        for compress in [false, true] {
            let root =
                scratch_dir(&format!("cancel_before_read_{game:?}_{compress}")).join("Example");
            let mut data = ArchiveData::new(&ArchiveRules::get(game), ArchiveType::Standard);
            // A missing source path proves the pre-read check stops before
            // opening the file (opening it would yield `Error::Archive`).
            assert!(data.add_file(root.join(r"meshes\unopened.nif"), 64));
            let planned = root.join(archive_name);
            let mut written = Vec::new();
            let calls = AtomicUsize::new(0);

            let error = ArchiveFileWriter
                .write(&data, compress, &root, &planned, &mut written, &|| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    true
                })
                .unwrap_err();

            assert!(
                matches!(error, Error::Cancelled),
                "{game:?} compress={compress}: expected Error::Cancelled, got {error:?}"
            );
            assert!(
                written.is_empty(),
                "{game:?} compress={compress}: expected 0 bytes written, got {}",
                written.len()
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "{game:?} compress={compress}: expected pre-read cancellation on first check"
            );
        }
    }
}

/// Cancelling after source reads succeed but before container writing starts
/// stops [`ArchiveFileWriter::write`] on the post-read check, returns
/// [`Error::Cancelled`], writes zero bytes, and releases every source mapping
/// for both BSA and BA2 containers.
#[test]
fn cancelling_before_writing_after_reads_succeed_writes_zero_bytes() {
    for (game, archive_name) in [(Game::Sse, "mod.bsa"), (Game::Fo4, "mod - Main.ba2")] {
        for compress in [false, true] {
            let root =
                scratch_dir(&format!("cancel_before_write_{game:?}_{compress}")).join("Example");
            let payload = b"NiTriShape ".repeat(100);
            let source = write_file(&root, r"meshes\asset.nif", &payload);
            let mut data = ArchiveData::new(&ArchiveRules::get(game), ArchiveType::Standard);
            assert!(data.add_file(source.clone(), payload.len() as u64));
            let planned = root.join(archive_name);
            let mut written = Vec::new();
            let calls = AtomicUsize::new(0);

            // Call 0 is the pre-read check for the single source (returns false
            // so reading and optional compression run to completion); call 1 is
            // the post-read check immediately before writing to `out`.
            let error = ArchiveFileWriter
                .write(&data, compress, &root, &planned, &mut written, &|| {
                    calls.fetch_add(1, Ordering::SeqCst) >= 1
                })
                .unwrap_err();

            assert!(
                matches!(error, Error::Cancelled),
                "{game:?} compress={compress}: expected Error::Cancelled, got {error:?}"
            );
            assert!(
                written.is_empty(),
                "{game:?} compress={compress}: expected 0 bytes written, got {}",
                written.len()
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "{game:?} compress={compress}: expected pre-read pass followed by post-read cancellation"
            );
            // Any uncompressed source mapping prepared before cancellation must
            // be released before `write` returns.
            std::fs::remove_file(&source).unwrap();
        }
    }
}

/// An Archive written into an output its caller created, as CAO fills a staged
/// file, round-trips through [`ArchiveFileReader`], and its sources are
/// released when the call returns.
#[test]
fn an_archive_written_into_an_open_output_round_trips() {
    let root = mod_root("round_trip_into_open_output");
    let rules = ArchiveRules::get(Game::Sse);
    let archives = plan(&root, &rules);
    let out = root.with_file_name("Staged.bsa");
    let mut file = File::create_new(&out).unwrap();
    ArchiveFileWriter
        .write(&archives[0], false, &root, &out, &mut file, &|| false)
        .unwrap();
    drop(file);
    assert_eq!(
        assert_round_trips(&out, &root).len(),
        archives[0].files().len()
    );
    for source in archives[0].files() {
        std::fs::remove_file(source).unwrap();
    }
}

#[test]
fn unknown_magic_is_not_an_archive() {
    let dir = scratch_dir("round_trip_unknown_magic");
    let path = write_file(&dir, "Fake.bsa", b"not an archive at all");

    let error = ArchiveFileReader::default()
        .list_entries(&path)
        .unwrap_err();
    assert!(
        matches!(&error, Error::Archive(detail) if detail == "Unrecognized Archive format."),
        "{error:?}"
    );
}

#[test]
fn sources_can_be_deleted_once_written() {
    // Uncompressed files are memory-mapped from their sources while writing;
    // every mapping must be gone when `ArchiveFileWriter::write` returns
    // (Windows refuses to delete a mapped file).
    let root = mod_root("round_trip_sources_released");
    let rules = ArchiveRules::get(Game::Sse);
    write_all(&root, &plan(&root, &rules), &rules, false);
    for relative in [MESH, SCRIPT, SOUND, TEXTURE] {
        std::fs::remove_file(root.join(relative)).unwrap();
    }
}

/// A BSA whose directory and file names are both Windows-1252, beside one
/// that is plain ASCII, lists both and extracts each by its listed name.
#[test]
fn a_windows_1252_bsa_name_is_listed_and_extracted() {
    let path = archive_output("bsa-windows-1252");
    let accented: tes4::Directory = [(
        tes4::DirectoryKey::from(WINDOWS_1252_FILE),
        tes4::File::from_decompressed(b"accented bytes".as_slice()),
    )]
    .into_iter()
    .collect();
    let plain: tes4::Directory = [(
        tes4::DirectoryKey::from("plain.dds"),
        tes4::File::from_decompressed(b"plain bytes".as_slice()),
    )]
    .into_iter()
    .collect();
    let archive: tes4::Archive = [
        (tes4::ArchiveKey::from(WINDOWS_1252_DIRECTORY), accented),
        (tes4::ArchiveKey::from("textures"), plain),
    ]
    .into_iter()
    .collect();
    let options = tes4::ArchiveOptions::builder()
        .version(tes4::Version::v105)
        .flags(tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS)
        .build();
    let mut handle = File::create(&path).unwrap();
    archive.write(&mut handle, &options).unwrap();
    drop(handle);

    let reader = ArchiveFileReader::default();
    let mut names: Vec<String> = reader
        .list_entries(&path)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    names.sort();

    assert_eq!(names, [r"textures\plain.dds", r"textures\rüstung\café.dds"]);
    for (name, bytes) in [
        (r"textures\rüstung\café.dds", b"accented bytes".as_slice()),
        (r"textures\plain.dds", b"plain bytes".as_slice()),
    ] {
        let mut extracted = Vec::new();
        reader.extract_entry(&path, name, &mut extracted).unwrap();
        assert_eq!(extracted, bytes, "{name}");
    }
    reader.release();
}

/// A BA2 name is one string, decoded the same way.
#[test]
fn a_windows_1252_ba2_name_is_listed_and_extracted() {
    let path = archive_output("ba2-windows-1252");
    let mut name = b"textures\\".to_vec();
    name.extend_from_slice(WINDOWS_1252_FILE);
    let file: fo4::File = [fo4::Chunk::from_decompressed(b"general bytes".as_slice())]
        .into_iter()
        .collect();
    let archive: fo4::Archive = [(fo4::ArchiveKey::from(name), file)].into_iter().collect();
    let options = fo4::ArchiveOptions::builder()
        .format(fo4::Format::GNRL)
        .version(fo4::Version::v1)
        .strings(true)
        .build();
    let mut handle = File::create(&path).unwrap();
    archive.write(&mut handle, &options).unwrap();
    drop(handle);

    let reader = ArchiveFileReader::default();
    let entries = reader.list_entries(&path).unwrap();

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, r"textures\café.dds");
    let mut extracted = Vec::new();
    reader
        .extract_entry(&path, &entries[0].name, &mut extracted)
        .unwrap();
    assert_eq!(extracted, b"general bytes");
    reader.release();
}
