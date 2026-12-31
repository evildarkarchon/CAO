//! Writing one planned Archive with `ba2`, setting explicitly every header
//! and compression option CAO requires.

use std::io::Write;
use std::path::Path;

use ba2::prelude::*;
use ba2::{CompressionResult, fo4, tes4};
use cao_archive_rules::{ArchiveData, ArchiveType, ArchiveVersion};
use cao_core::Error;
use cao_core::run::ArchiveWriter;
use rayon::prelude::*;

use super::ArchiveFileWriter;

impl ArchiveWriter for ArchiveFileWriter {
    /// Writes `archive`'s planned files, which live under the Mod Root `root`,
    /// into `out`, an output its caller already created and owns, such as a
    /// file CAO staged under Temporary Ownership. `archive_path` only names the
    /// output in errors.
    ///
    /// Nothing is written for an Archive with no files. Otherwise:
    ///
    /// - Files are compressed when `compress` is set, except in an
    ///   Incompressible Archive, and always in an FO4 DX10 Textures BA2. In a
    ///   BSA, a file is only compressed where that stores it in fewer bytes;
    ///   see [`smaller_stored`].
    /// - Each file is keyed by its path relative to `root`, with backslashes;
    ///   `ba2` stores names lowercase.
    /// - TES5 and SSE write BSA v104 and v105 with directory and file strings,
    ///   plus `COMPRESSED` when compressed, and no archive types. FO4 writes
    ///   BTDX v1 `GNRL` or `DX10` with a name table, zlib at FO4's level, and
    ///   DX10 mips chunked at 512x512 (`ba2`'s defaults would write no name
    ///   table).
    /// - Files are read and compressed in parallel.
    ///
    /// Every file is read and compressed into memory before the first byte
    /// reaches `out`, and every source mapping is released before this returns.
    /// Peak memory is about the stored size of the whole Archive, with every
    /// source mapped at once: for a BSA at most its game's Archive Size Cap
    /// ([`cao_archive_rules::ArchiveRules::size_cap`], 2 GiB), and for a BA2,
    /// which has no cap, up to its Archive Limit
    /// ([`cao_archive_rules::ArchiveRules::archive_limit`]) or more for a
    /// single file past it.
    ///
    /// `cancelled` is asked before each file is read, from the threads that
    /// read them, and once more before anything is written. Once it answers
    /// yes, no further file is read and nothing is written (audit BE-8), so a
    /// cancel waits only for the files already being read, never for the whole
    /// Archive.
    ///
    /// # Errors
    ///
    /// - [`Error::Cancelled`] when `cancelled` answered yes; `out` is then
    ///   untouched.
    /// - [`Error::Archive`] when a source has no usable key, cannot be read or
    ///   compressed, a BSA would overflow 32-bit sizes/offsets or exceed its
    ///   game's Archive Size Cap, or writing to `out` fails.
    fn write(
        &self,
        archive: &ArchiveData,
        compress: bool,
        root: &Path,
        archive_path: &Path,
        out: &mut dyn Write,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), Error> {
        if archive.is_empty() {
            return Ok(());
        }
        let prepared = prepare(archive, compress, root, cancelled)?;
        if cancelled() {
            return Err(Error::Cancelled);
        }
        prepared.write(archive_path, out)
    }
}

/// An Archive read and compressed in memory, with the options it is written with.
/// A BSA also carries its game's size cap, if any.
enum PreparedArchive {
    Tes4(tes4::Archive<'static>, tes4::ArchiveOptions, Option<u64>),
    Fo4(fo4::Archive<'static>, fo4::ArchiveOptions),
}

impl PreparedArchive {
    /// Writes the Archive to `out`; `archive_path` names it in errors.
    fn write(&self, archive_path: &Path, mut out: &mut dyn Write) -> Result<(), Error> {
        match self {
            Self::Tes4(archive, options, cap) => {
                Tes4Writer::new(archive, options, archive_path).write(*cap, out)
            }
            // BA2 data offsets are 64-bit, so a BA2 past 4 GiB is valid; any
            // `ba2` error is reported as it is.
            Self::Fo4(archive, options) => archive
                .write(&mut out, options)
                .map_err(|source| super::archive_error(archive_path, source)),
        }
    }
}

/// Reads and compresses `archive`'s files, which live under `root`, in
/// parallel, and builds the Archive with every option set explicitly.
///
/// `cancelled` is asked before each file is read; a yes stops the read as
/// [`Error::Cancelled`]. Rayon's collection into a `Result` stops handing out
/// files once one fails, so the files still unread are skipped.
fn prepare(
    archive: &ArchiveData,
    compress: bool,
    root: &Path,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<PreparedArchive, Error> {
    let check = || {
        if cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    let version = archive.version();
    let compressed = (compress && archive.archive_type() != ArchiveType::Incompressible)
        || version == ArchiveVersion::Fo4Dx;
    let compression_result = if compressed {
        CompressionResult::Compressed
    } else {
        CompressionResult::Decompressed
    };
    let sources = archive
        .files()
        .iter()
        .map(|path| Ok((archive_key(path, root)?, path.as_path())))
        .collect::<Result<Vec<_>, Error>>()?;

    match version {
        ArchiveVersion::Tes5 | ArchiveVersion::Sse => {
            let version = if version == ArchiveVersion::Tes5 {
                tes4::Version::v104
            } else {
                tes4::Version::v105
            };
            // Read as they are; `smaller_stored` then compresses each file only
            // where that shrinks it.
            let read_options = tes4::FileReadOptions::builder()
                .version(version)
                .compression_result(CompressionResult::Decompressed)
                .build();
            let compression = tes4::FileCompressionOptions::builder()
                .version(version)
                .build();
            let files = sources
                .into_par_iter()
                .map(|(key, path)| {
                    check()?;
                    let file = tes4::File::read(path, &read_options)
                        .map_err(|source| super::archive_error(path, source))?;
                    let file = if compressed {
                        smaller_stored(file, &compression)
                            .map_err(|source| super::archive_error(path, source))?
                    } else {
                        file
                    };
                    Ok((key, file))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            let mut flags =
                tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS;
            if compressed {
                flags |= tes4::ArchiveFlags::COMPRESSED;
            }
            let options = tes4::ArchiveOptions::builder()
                .version(version)
                .flags(flags)
                .types(tes4::ArchiveTypes::empty())
                .build();
            Ok(PreparedArchive::Tes4(
                tes4_archive(files),
                options,
                archive.size_cap(),
            ))
        }
        ArchiveVersion::Fo4 | ArchiveVersion::Fo4Dx => {
            let format = if version == ArchiveVersion::Fo4Dx {
                fo4::Format::DX10
            } else {
                fo4::Format::GNRL
            };
            let read_options = fo4::FileReadOptions::builder()
                .format(format)
                .compression_format(fo4::CompressionFormat::Zip)
                .compression_level(fo4::CompressionLevel::FO4)
                .compression_result(compression_result)
                .mip_chunk_width(512)
                .mip_chunk_height(512)
                .build();
            let files = sources
                .into_par_iter()
                .map(|(key, path)| {
                    check()?;
                    fo4::File::read(path, &read_options)
                        .map(|file| (key, file))
                        .map_err(|source| super::archive_error(path, source))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut archive = fo4::Archive::new();
            for (key, file) in files {
                let key = fo4::ArchiveKey::from(key);
                // Keep the first file for a name, as the sorted sources give it.
                if archive.get(&key).is_none() {
                    archive.insert(key, file);
                }
            }
            let options = fo4::ArchiveOptions::builder()
                .format(format)
                .version(fo4::Version::v1)
                .strings(true)
                .compression_format(fo4::CompressionFormat::Zip)
                .build();
            Ok(PreparedArchive::Fo4(archive, options))
        }
    }
}

/// `file`, compressed when that stores it in fewer bytes, and otherwise as it
/// is.
///
/// A compressed BSA file is its compressed bytes plus a 4-byte original size,
/// and zlib or LZ4 can grow data that is already dense. A file stored as it is
/// carries the per-file toggle bit, which the game reads as "not compressed" in
/// a compressed Archive. Keeping the smaller form means no file ever takes more
/// bytes than its source, which is what lets planning bound a BSA by its
/// sources' sizes and keep it within its game's size cap.
fn smaller_stored(
    file: tes4::File<'static>,
    options: &tes4::FileCompressionOptions,
) -> Result<tes4::File<'static>, tes4::Error> {
    let packed = file.compress(options)?;
    // The original-size prefix every compressed file carries.
    let prefix = std::mem::size_of::<u32>();
    Ok(if packed.len() + prefix < file.len() {
        packed
    } else {
        file
    })
}

/// The name a source is stored under: its path relative to `root`, with
/// backslashes.
fn archive_key(path: &Path, root: &Path) -> Result<String, Error> {
    let relative = path.strip_prefix(root).map_err(|_| {
        Error::Archive(format!(
            "`{}` is not inside `{}`",
            path.display(),
            root.display()
        ))
    })?;
    let relative = relative.to_str().ok_or_else(|| {
        Error::Archive(format!("`{}` is not a valid Unicode name", path.display()))
    })?;
    Ok(relative.replace('/', "\\"))
}

/// Groups keyed files into a TES4 archive: the directory is everything before the
/// last backslash (empty for a root-level file), the file name the rest. The first
/// file for a name wins.
fn tes4_archive(files: Vec<(String, tes4::File<'static>)>) -> tes4::Archive<'static> {
    let mut archive = tes4::Archive::new();
    for (key, file) in files {
        let (directory, name) = key.rsplit_once('\\').unwrap_or(("", &key));
        let directory_key = tes4::ArchiveKey::from(directory);
        let file_key = tes4::DirectoryKey::from(name);
        match archive.get_mut(&directory_key) {
            Some(directory) => {
                if directory.get(&file_key).is_none() {
                    directory.insert(file_key, file);
                }
            }
            None => {
                let directory: tes4::Directory = [(file_key, file)].into_iter().collect();
                archive.insert(directory_key, directory);
            }
        }
    }
    archive
}

/// A prepared TES4 archive bundled with its header options and logical output
/// path for size-cap validation and writing.
struct Tes4Writer<'a, 'b> {
    archive: &'a tes4::Archive<'b>,
    options: &'a tes4::ArchiveOptions,
    out_path: &'a Path,
}

impl<'a, 'b> Tes4Writer<'a, 'b> {
    fn new(
        archive: &'a tes4::Archive<'b>,
        options: &'a tes4::ArchiveOptions,
        out_path: &'a Path,
    ) -> Self {
        Self {
            archive,
            options,
            out_path,
        }
    }

    /// Writes the TES4 archive to `out`, validating 32-bit layout limits and
    /// any game Archive Size Cap before the first byte reaches `out`.
    ///
    /// `ba2` writes the BSA header and directory records into its stream before
    /// encountering a 32-bit file-size truncation (1 GiB+) or data-offset
    /// overflow (>4 GiB). Measuring the archive into a [`ByteCounter`] first
    /// checks both 32-bit limits and any `cap` without copying data and
    /// guarantees zero bytes reach `out` when either check fails.
    fn write<W: Write + ?Sized>(&self, cap: Option<u64>, out: &mut W) -> Result<(), Error> {
        match cap {
            Some(cap) => self.check_size_cap(cap)?,
            None => {
                self.measure()?;
            }
        }
        self.write_raw(out)
    }

    /// Streams the TES4 archive directly to `out`, mapping 32-bit BSA overflow
    /// and truncation to the too-large error wording and other `ba2` errors to
    /// [`Error::Archive`].
    fn write_raw<W: Write + ?Sized>(&self, mut out: &mut W) -> Result<(), Error> {
        self.archive
            .write(&mut out, self.options)
            .map_err(|source| match source {
                tes4::Error::IntegralOverflow | tes4::Error::IntegralTruncation => Error::Archive(
                    format!(
                        "`{}` would be too large for a BSA, which cannot exceed 4 GiB or hold a file of 1 GiB or more",
                        self.out_path.display()
                    ),
                ),
                source => super::archive_error(self.out_path, source),
            })
    }

    /// Measures the exact byte length the TES4 archive writes to, rejecting
    /// archives that overflow 32-bit BSA sizes or offsets.
    fn measure(&self) -> Result<u64, Error> {
        let mut counter = ByteCounter(0);
        self.write_raw(&mut counter)?;
        Ok(counter.0)
    }

    /// Refuses a BSA that would take more than `cap` bytes, before any byte
    /// reaches its output.
    ///
    /// Planning keeps every BSA within its game's size cap, so this never fires
    /// for an Archive CAO planned, unless that plan's bound is wrong. It is the
    /// guarantee that no BSA past the cap is ever written: the Archive is
    /// measured by writing it into a counter, which copies no data, so it costs
    /// a fraction of reading and compressing the files.
    fn check_size_cap(&self, cap: u64) -> Result<(), Error> {
        let size = self.measure()?;
        if size > cap {
            return Err(Error::Archive(format!(
                "`{}` would be {size} bytes, past the {cap}-byte limit its game can load",
                self.out_path.display(),
            )));
        }
        Ok(())
    }
}

/// A [`Write`] that only counts the bytes written to it.
struct ByteCounter(u64);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 64 MiB: 65 of these pass 4 GiB, 63 do not.
    const BLOCK: usize = 64 << 20;

    /// A v105 BSA of `count` uncompressed files that all borrow `block`, so a
    /// multi-GiB layout costs one buffer. `vec!` zeroes lazily, so even a large
    /// `block` is never touched while `ba2` lays the archive out.
    fn borrowed_bsa(block: &[u8], count: usize) -> (tes4::Archive<'_>, tes4::ArchiveOptions) {
        let directory: tes4::Directory = (0..count)
            .map(|index| {
                (
                    tes4::DirectoryKey::from(format!("{index}.nif")),
                    tes4::File::from_decompressed(block),
                )
            })
            .collect();
        let archive = [(tes4::ArchiveKey::from("meshes"), directory)]
            .into_iter()
            .collect();
        let options = tes4::ArchiveOptions::builder()
            .version(tes4::Version::v105)
            .flags(tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS)
            .build();
        (archive, options)
    }

    /// Asserts writing `archive` fails as too large, names the logical output
    /// path, and writes zero bytes before failing.
    fn assert_too_large(archive: &tes4::Archive<'_>, options: &tes4::ArchiveOptions, name: &str) {
        let writer = Tes4Writer::new(archive, options, Path::new(name));
        let mut counter = ByteCounter(0);
        let error = writer.write(None, &mut counter).unwrap_err();
        assert!(
            matches!(
                &error,
                Error::Archive(detail)
                    if detail.contains(name) && detail.contains("too large for a BSA")
            ),
            "{error:?}"
        );
        assert_eq!(counter.0, 0);
    }

    /// The size-cap check measures exactly the bytes the BSA is written as, and
    /// refuses it one byte under that.
    #[test]
    fn the_size_cap_check_refuses_a_bsa_one_byte_past_its_cap() {
        let block = vec![7u8; 100];
        let (archive, options) = borrowed_bsa(&block, 3);
        let out = Path::new("size-cap.bsa");
        let writer = Tes4Writer::new(&archive, &options, out);
        let mut bytes = Vec::new();
        writer.write(None, &mut bytes).unwrap();
        let written = bytes.len() as u64;

        writer.check_size_cap(written).unwrap();
        let error = writer.check_size_cap(written - 1).unwrap_err();
        let expected = format!(
            "`{}` would be {written} bytes, past the {}-byte limit its game can load",
            out.display(),
            written - 1
        );
        assert!(
            matches!(&error, Error::Archive(detail) if detail == &expected),
            "{error:?}"
        );
    }

    /// A BSA that would pass 4 GiB exceeds 32-bit BSA offsets, so writing fails
    /// with an error and writes nothing. Driven with borrowed in-memory files:
    /// 65 views of one 64 MiB buffer make 4160 MiB.
    #[test]
    fn a_bsa_over_4_gib_is_an_error_and_writes_nothing() {
        let block = vec![0u8; BLOCK];
        let (archive, options) = borrowed_bsa(&block, 65);
        assert_too_large(&archive, &options, "over-4-gib.bsa");
    }

    /// The same files, two fewer, fit: the error is the 4 GiB limit, not the files.
    #[test]
    fn a_bsa_just_under_4_gib_lays_out_without_error() {
        let block = vec![0u8; BLOCK];
        let (archive, options) = borrowed_bsa(&block, 63);
        // 4032 MiB to a sink: nothing reaches the disk.
        archive.write(&mut std::io::sink(), &options).unwrap();
    }

    /// One file of 1 GiB would collide with a BSA entry's flag bits, so writing
    /// fails with an error and writes nothing.
    #[test]
    fn a_bsa_file_of_1_gib_is_an_error() {
        let block = vec![0u8; 1 << 30];
        let (archive, options) = borrowed_bsa(&block, 1);
        assert_too_large(&archive, &options, "over-1-gib-file.bsa");
    }
}
