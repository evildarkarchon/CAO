//! Direct `ba2` helpers for building fixture Archives and inspecting packed
//! BSAs in external black-box integration tests.

use std::io::{BufWriter, Write};
use std::path::Path;

use ba2::prelude::*;
use ba2::{CompressionResult, fo4, tes4};

/// One entry inspected directly from a TES4/SSE BSA via `ba2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BsaEntry {
    /// Stored path normalized to lowercase with backslashes.
    pub name: String,
    /// Uncompressed payload length in bytes.
    pub decompressed_size: u64,
    /// Whether the entry is stored compressed in the BSA.
    pub compressed: bool,
}

/// Writes an SSE Standard BSA (`v105`, directory and file strings) at `out`
/// holding `files`, each a game path with its raw bytes.
///
/// Entries are read from memory, so no source mappings are held when this
/// returns.
pub fn write_sse_bsa(out: &Path, compress: bool, files: &[(&str, impl AsRef<[u8]>)]) {
    let compression = tes4::FileCompressionOptions::builder()
        .version(tes4::Version::v105)
        .build();
    let mut archive = tes4::Archive::new();
    for (game_path, bytes) in files {
        let normalized = game_path.replace('/', "\\");
        let (directory, file_name) = normalized.rsplit_once('\\').unwrap_or(("", &normalized));
        let directory_key = tes4::ArchiveKey::from(directory);
        let file_key = tes4::DirectoryKey::from(file_name);
        let mut file = tes4::File::from_decompressed(bytes.as_ref());
        if compress {
            let packed = file.compress(&compression).unwrap();
            if packed.len() + std::mem::size_of::<u32>() < file.len() {
                file = packed;
            }
        }
        match archive.get_mut(&directory_key) {
            Some(entries) => {
                if entries.get(&file_key).is_none() {
                    entries.insert(file_key, file);
                }
            }
            None => {
                let entries: tes4::Directory = [(file_key, file)].into_iter().collect();
                archive.insert(directory_key, entries);
            }
        }
    }
    let mut flags = tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS;
    if compress {
        flags |= tes4::ArchiveFlags::COMPRESSED;
    }
    let options = tes4::ArchiveOptions::builder()
        .version(tes4::Version::v105)
        .flags(flags)
        .types(tes4::ArchiveTypes::empty())
        .build();
    write_file(out, |handle| archive.write(handle, &options).unwrap());
}

/// Writes an FO4 Main (`GNRL`) BA2 with a name table at `out` holding `files`.
///
/// Entries are read from memory, so no source mappings are held when this
/// returns.
pub fn write_fo4_gnrl_ba2(out: &Path, compress: bool, files: &[(&str, impl AsRef<[u8]>)]) {
    write_fo4_ba2(out, fo4::Format::GNRL, compress, files);
}

/// Writes an FO4 Textures (`DX10`) BA2 with a name table, compression, and
/// 512×512 mip chunking (supporting cubemaps) at `out` holding `files`.
///
/// Entries are read from memory, so no source mappings are held when this
/// returns.
pub fn write_fo4_dx10_ba2(out: &Path, files: &[(&str, impl AsRef<[u8]>)]) {
    write_fo4_ba2(out, fo4::Format::DX10, true, files);
}

fn write_fo4_ba2(
    out: &Path,
    format: fo4::Format,
    compress: bool,
    files: &[(&str, impl AsRef<[u8]>)],
) {
    let compression_result = if compress {
        CompressionResult::Compressed
    } else {
        CompressionResult::Decompressed
    };
    let read_options = fo4::FileReadOptions::builder()
        .format(format)
        .compression_format(fo4::CompressionFormat::Zip)
        .compression_level(fo4::CompressionLevel::FO4)
        .compression_result(compression_result)
        .mip_chunk_width(512)
        .mip_chunk_height(512)
        .build();
    let mut archive = fo4::Archive::new();
    for (game_path, bytes) in files {
        let key = fo4::ArchiveKey::from(game_path.replace('/', "\\"));
        if archive.get(&key).is_none() {
            let file = fo4::File::read(ba2::Borrowed(bytes.as_ref()), &read_options).unwrap();
            archive.insert(key, file);
        }
    }
    let options = fo4::ArchiveOptions::builder()
        .format(format)
        .version(fo4::Version::v1)
        .strings(true)
        .compression_format(fo4::CompressionFormat::Zip)
        .build();
    write_file(out, |handle| archive.write(handle, &options).unwrap());
}

fn write_file(out: &Path, write: impl FnOnce(&mut BufWriter<std::fs::File>)) {
    if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut handle = BufWriter::new(std::fs::File::create(out).unwrap());
    write(&mut handle);
    handle.flush().unwrap();
}

/// Inspects every entry of a TES4/SSE BSA directly via `ba2`, sorted by name.
///
/// The Archive mapping is released before this returns.
pub fn read_bsa_entries(path: &Path) -> Vec<BsaEntry> {
    let (archive, _) = tes4::Archive::read(path).unwrap();
    let mut entries = Vec::new();
    for (directory_key, directory) in &archive {
        let directory_name = directory_key.name().to_string();
        for (file_key, file) in directory {
            let file_name = file_key.name().to_string();
            let name = if directory_name.is_empty() {
                file_name
            } else {
                format!("{directory_name}\\{file_name}")
            };
            entries.push(BsaEntry {
                name: name.replace('/', "\\").to_lowercase(),
                decompressed_size: file.decompressed_len().unwrap_or(file.len()) as u64,
                compressed: file.is_compressed(),
            });
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    entries
}
