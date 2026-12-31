//! Reading an existing Archive: its inventory and the decompressed bytes of each
//! Archived Asset.

use std::fs::File as FsFile;
use std::io::Write;
use std::path::{Path, PathBuf};

use ba2::prelude::*;
use ba2::{FileFormat, fo4, tes3, tes4};
use cao_core::Error;
use cao_core::run::ArchiveEntry;

/// The bytes a DX10 texture's rebuilt DDS header takes: the magic, the 124-byte
/// header and the 20-byte DX10 extension.
const DX10_HEADER_LEN: u64 = 4 + 124 + 20;

/// An Archive opened for reading.
///
/// `ba2` memory-maps the file and every Archived Asset borrows that mapping, so
/// the Archive file cannot be deleted or renamed on Windows until this is dropped.
pub(super) struct ReadArchive {
    path: PathBuf,
    inner: Inner,
}

/// The parsed Archive, by format. TES4 and FO4 keep the header options they were
/// read with: extraction needs the TES4 version's codec, the FO4 compression
/// format, and the FO4 container kind (`GNRL` or `DX10`) to rebuild DDS headers.
enum Inner {
    Tes3(tes3::Archive<'static>),
    Tes4(tes4::Archive<'static>, tes4::ArchiveOptions),
    Fo4(fo4::Archive<'static>, fo4::ArchiveOptions),
}

impl ReadArchive {
    /// Opens the Archive at `path`, rejecting unrecognized magics and parse
    /// failures as [`Error::Archive`].
    pub(super) fn open(path: &Path) -> Result<Self, Error> {
        let mut file = FsFile::open(path).map_err(|source| {
            Error::Archive(format!("cannot access `{}`: {source}", path.display()))
        })?;
        let Some(format) = ba2::guess_format(&mut file) else {
            return Err(Error::Archive("Unrecognized Archive format.".to_owned()));
        };
        // `ba2` maps the whole file from this handle; the bytes `guess_format`
        // consumed do not matter to a mapping.
        let inner = match format {
            FileFormat::TES3 => tes3::Archive::read(&file)
                .map(Inner::Tes3)
                .map_err(|source| Error::Archive(format!("`{}`: {source}", path.display())))?,
            FileFormat::TES4 => tes4::Archive::read(&file)
                .map(|(archive, options)| Inner::Tes4(archive, options))
                .map_err(|source| Error::Archive(format!("`{}`: {source}", path.display())))?,
            FileFormat::FO4 => fo4::Archive::read(&file)
                .map(|(archive, options)| Inner::Fo4(archive, options))
                .map_err(|source| Error::Archive(format!("`{}`: {source}", path.display())))?,
        };
        Ok(Self {
            path: path.to_path_buf(),
            inner,
        })
    }

    /// The path this Archive was opened from.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Lists every Archived Asset, in the Archive's own (hash) order.
    ///
    /// Stored names are bytes. Each name (for TES4, its directory and its file
    /// name separately) is decoded as UTF-8 when valid UTF-8 and as
    /// Windows-1252 otherwise, which an author's accented names usually are.
    /// TES4 names join directory and file with a backslash and normalize `/`
    /// to `\`; FO4 and TES3 names are kept as stored. Every byte decodes, so
    /// no name makes the Archive unreadable; [`Self::extract`] finds the entry
    /// again by its stored bytes.
    pub(super) fn list_entries(&self) -> Vec<ArchiveEntry> {
        let mut entries = Vec::new();
        match &self.inner {
            Inner::Tes3(archive) => {
                for (key, file) in archive {
                    entries.push(ArchiveEntry {
                        name: decode(key.name()),
                        decompressed_size: file.len() as u64,
                    });
                }
            }
            Inner::Tes4(archive, _) => {
                for (directory_key, directory) in archive {
                    let directory_name = decode(directory_key.name());
                    for (file_key, file) in directory {
                        let file_name = decode(file_key.name());
                        let name = if directory_name.is_empty() {
                            file_name
                        } else {
                            format!("{directory_name}\\{file_name}")
                        };
                        entries.push(ArchiveEntry {
                            name: name.replace('/', "\\"),
                            decompressed_size: file.decompressed_len().unwrap_or(file.len()) as u64,
                        });
                    }
                }
            }
            Inner::Fo4(archive, options) => {
                let header = if options.format() == fo4::Format::DX10 {
                    DX10_HEADER_LEN
                } else {
                    0
                };
                for (key, file) in archive {
                    let data: u64 = file
                        .iter()
                        .map(|chunk| chunk.decompressed_len().unwrap_or(chunk.len()) as u64)
                        .sum();
                    entries.push(ArchiveEntry {
                        name: decode(key.name()),
                        decompressed_size: data + header,
                    });
                }
            }
        }
        entries
    }

    /// Writes the decompressed bytes of the Archived Asset `name` to `out`. A
    /// DX10 texture gets a rebuilt DDS header; a cubemap's lists all six
    /// faces, including DX10-only formats (BC7, BC6H, sRGB).
    ///
    /// `name` is looked up by its hash, so case and `/` versus `\` do not
    /// matter. A name [`Self::list_entries`] decoded from Windows-1252 is
    /// found by its stored bytes: each name (for TES4, its directory and its
    /// file name) is tried as UTF-8 first and then encoded back to
    /// Windows-1252.
    pub(super) fn extract(&self, name: &str, out: &mut dyn Write) -> Result<(), Error> {
        let missing = || {
            Error::Archive(format!(
                "`{}` holds no asset named `{name}`",
                self.path.display()
            ))
        };
        match &self.inner {
            Inner::Tes3(archive) => {
                let file = stored_names(name)
                    .find_map(|stored| archive.get(&tes3::ArchiveKey::from(stored)))
                    .ok_or_else(missing)?;
                file.write(out).map_err(|source| {
                    Error::Archive(format!("`{}`: {source}", self.path.display()))
                })
            }
            Inner::Tes4(archive, options) => {
                let normalized = name.replace('/', "\\");
                let (directory, file) = normalized.rsplit_once('\\').unwrap_or(("", &normalized));
                let file = stored_names(directory)
                    .find_map(|stored| archive.get(&tes4::ArchiveKey::from(stored)))
                    .and_then(|directory| {
                        stored_names(file)
                            .find_map(|stored| directory.get(&tes4::DirectoryKey::from(stored)))
                    })
                    .ok_or_else(missing)?;
                file.write(out, &options.into()).map_err(|source| {
                    Error::Archive(format!("`{}`: {source}", self.path.display()))
                })
            }
            Inner::Fo4(archive, options) => {
                let file = stored_names(name)
                    .find_map(|stored| archive.get(&fo4::ArchiveKey::from(stored)))
                    .ok_or_else(missing)?;
                file.write(out, &options.into()).map_err(|source| {
                    Error::Archive(format!("`{}`: {source}", self.path.display()))
                })
            }
        }
    }
}

/// The characters Windows-1252 assigns to bytes 0x80 to 0x9F, as the WHATWG
/// Encoding Standard decodes them. The five bytes the code page leaves
/// undefined decode to the C1 control of the same value, so every byte has
/// exactly one character and the decoding can be reversed.
const WINDOWS_1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// Decodes a stored name: as UTF-8 when it is valid UTF-8, and otherwise as
/// Windows-1252, which never fails.
///
/// A name that is neither, such as one written in the Cyrillic code page,
/// still decodes, to the Windows-1252 reading of its bytes. Whether that is
/// a safe Windows path is for the caller's path rules to decide.
fn decode(name: &ba2::BStr) -> String {
    match std::str::from_utf8(name) {
        Ok(text) => text.to_owned(),
        Err(_) => name
            .iter()
            .map(|&byte| match byte {
                0x80..=0x9F => WINDOWS_1252_HIGH[usize::from(byte - 0x80)],
                _ => char::from(byte),
            })
            .collect(),
    }
}

/// The Windows-1252 bytes of `name`, or `None` when a character has none.
/// The inverse of [`decode`]'s fallback.
fn encode_windows_1252(name: &str) -> Option<Vec<u8>> {
    name.chars()
        .map(|character| match u32::from(character) {
            code @ (0..=0x7F | 0xA0..=0xFF) => u8::try_from(code).ok(),
            _ => WINDOWS_1252_HIGH
                .iter()
                .position(|&high| high == character)
                .and_then(|index| u8::try_from(index + 0x80).ok()),
        })
        .collect()
}

/// The stored bytes `name` may have come from, in the order to try them:
/// its UTF-8 bytes, then, for a name that is not plain ASCII, its
/// Windows-1252 bytes when it has them.
fn stored_names(name: &str) -> impl Iterator<Item = Vec<u8>> {
    let utf8 = name.as_bytes().to_vec();
    let windows_1252 = if name.is_ascii() {
        None
    } else {
        encode_windows_1252(name)
    };
    std::iter::once(utf8).chain(windows_1252)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every byte decodes to one character and encodes back to itself, so a
    /// Windows-1252 name is always found again by its stored bytes.
    #[test]
    fn windows_1252_round_trips_every_byte() {
        let bytes: Vec<u8> = (0x80..=0xFF).collect();
        let decoded = decode(ba2::BStr::new(&bytes));
        assert_eq!(decoded.chars().count(), bytes.len());
        assert_eq!(encode_windows_1252(&decoded), Some(bytes));
        assert_eq!(decode(ba2::BStr::new(b"caf\xE9.dds")), "café.dds");
        assert_eq!(decode(ba2::BStr::new(b"\x80")), "€");
    }

    /// Valid UTF-8 is read as UTF-8, and its UTF-8 bytes are tried first.
    #[test]
    fn utf8_names_stay_utf8() {
        assert_eq!(decode(ba2::BStr::new("café.dds".as_bytes())), "café.dds");
        let tried: Vec<Vec<u8>> = stored_names("café.dds").collect();
        assert_eq!(
            tried,
            [b"caf\xC3\xA9.dds".to_vec(), b"caf\xE9.dds".to_vec()]
        );
        assert_eq!(stored_names("plain.dds").count(), 1);
        // A character Windows-1252 cannot spell is only tried as UTF-8.
        assert_eq!(stored_names("кот.dds").count(), 1);
    }
}
