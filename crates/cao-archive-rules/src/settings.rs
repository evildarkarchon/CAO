//! Per-game Archive Rules for the three supported games, plus file-type
//! classification by first path component.

use std::path::{Component, Path};

use crate::name::split_file_name;

/// A game whose Archive Rules CAO applies, as a profile's `[BSA] bsaGame`
/// names it. `cao-profiles` reads `bsaGame` straight into this enum, so a game
/// has one name.
///
/// CAO has Archive Rules for these three games only, so `cao-profiles` rejects
/// any other `bsaGame` rather than packing by another game's rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Game {
    /// Skyrim Legendary Edition (`bsaGame=3`).
    Tes5,
    /// Skyrim Special Edition (`bsaGame=4`).
    Sse,
    /// Fallout 4 (`bsaGame=5`).
    Fo4,
}

/// The container format an Archive is written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveVersion {
    /// BSA v104 with zlib, as Skyrim LE reads.
    Tes5,
    /// BSA v105 with LZ4 frames, as Skyrim SE reads.
    Sse,
    /// BTDX v1 `GNRL`: a general Fallout 4 BA2.
    Fo4,
    /// BTDX v1 `DX10`: a Fallout 4 texture BA2, always compressed and chunked.
    Fo4Dx,
}

/// A file kind [`file_type`] sorts a path into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileType {
    /// Packed into a compressed Standard Archive.
    Standard,
    /// Packed into a Textures Archive.
    Texture,
    /// Packed into an Incompressible Archive, which is never compressed.
    Incompressible,
    /// Matches no rule, so it is never packed and stays loose.
    Unpackable,
    /// A plugin of the game (`.esp` and friends); never packed.
    Plugin,
    /// An Archive of the game; never packed.
    Archive,
}

/// One classification rule: an extension allowed under some top-level
/// directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllowedPath {
    /// The extension, with its dot, in lowercase.
    pub extension: &'static str,
    /// The lowercase first path components, relative to the Mod Root, this
    /// rule accepts. `root` stands for the Mod Root itself; see
    /// [`AllowedPath::check`].
    pub directories: &'static [&'static str],
}

impl AllowedPath {
    const fn new(extension: &'static str, directories: &'static [&'static str]) -> Self {
        Self {
            extension,
            directories,
        }
    }

    /// Whether `path`, inside the Mod Root `root`, matches this rule.
    ///
    /// The extension is compared without regard to ASCII case. The directory
    /// is the lowercased first component of `path` relative to `root`, or
    /// `root` when `path` *is* `root`. A root-level file's first component is
    /// its own name, so the `.jpg`/`root` rule only matches under a folder
    /// literally named `root`.
    pub fn check(&self, path: &Path, root: &Path) -> bool {
        if !extension_of(path).eq_ignore_ascii_case(self.extension) {
            return false;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        match relative.components().next() {
            None => self.directories.contains(&"root"),
            Some(Component::Normal(first)) => first.to_str().is_some_and(|first| {
                self.directories
                    .iter()
                    .any(|directory| first.eq_ignore_ascii_case(directory))
            }),
            Some(_) => false,
        }
    }
}

/// Classifies `path`, inside the Mod Root `root`, under `rules`.
///
/// Rules are tried in order: Standard, Texture, Incompressible, then a plugin
/// extension, then the Archive extension; anything else is
/// [`FileType::Unpackable`] and stays loose. The plugin and Archive checks
/// compare the extension without regard to ASCII case, and ignore the
/// directory.
pub fn file_type(path: &Path, root: &Path, rules: &ArchiveRules) -> FileType {
    let matches = |allowed: &[AllowedPath]| allowed.iter().any(|rule| rule.check(path, root));
    if matches(rules.standard_files) {
        return FileType::Standard;
    }
    if matches(rules.texture_files) {
        return FileType::Texture;
    }
    if matches(rules.incompressible_files) {
        return FileType::Incompressible;
    }
    let extension = extension_of(path);
    if rules
        .plugin_extensions
        .iter()
        .any(|plugin| extension.eq_ignore_ascii_case(plugin))
    {
        return FileType::Plugin;
    }
    if extension.eq_ignore_ascii_case(rules.extension) {
        return FileType::Archive;
    }
    FileType::Unpackable
}

/// The extension of `path`'s file name with its dot, or empty when the name
/// has none or is not Unicode.
pub(crate) fn extension_of(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .map_or("", |name| split_file_name(name).1)
}

/// The 49-byte Dummy Plugins: a `TES4` record holding a `HEDR` and an empty
/// `CNAM`. SSE's and FO4's carry the ESL flag (`0x200`).
mod dummy {
    pub const TES5: [u8; 49] = [
        0x54, 0x45, 0x53, 0x34, 0x19, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x2B, 0x00, 0x00, 0x00, 0x48, 0x45, 0x44, 0x52, 0x0C, 0x00,
        0x9A, 0x99, 0xD9, 0x3F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x43, 0x4E, 0x41,
        0x4D, 0x01, 0x00, 0x00,
    ];

    pub const SSE: [u8; 49] = [
        0x54, 0x45, 0x53, 0x34, 0x19, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x48, 0x45, 0x44, 0x52, 0x0C, 0x00,
        0x9A, 0x99, 0xD9, 0x3F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x43, 0x4E, 0x41,
        0x4D, 0x01, 0x00, 0x00,
    ];

    pub const FO4: [u8; 49] = [
        0x54, 0x45, 0x53, 0x34, 0x19, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x83, 0x00, 0x00, 0x00, 0x48, 0x45, 0x44, 0x52, 0x0C, 0x00,
        0x33, 0x33, 0x73, 0x3F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x43, 0x4E, 0x41,
        0x4D, 0x01, 0x00, 0x00,
    ];
}

/// SSE's (and TES5's) Standard files.
const STANDARD_SSE: &[AllowedPath] = &[
    AllowedPath::new(".bgem", &["materials"]),
    AllowedPath::new(".bgsm", &["materials"]),
    AllowedPath::new(".bto", &["meshes"]),
    AllowedPath::new(".btr", &["meshes"]),
    AllowedPath::new(".btt", &["meshes"]),
    AllowedPath::new(".cgid", &["grass"]),
    AllowedPath::new(".dlodsettings", &["lodsettings"]),
    AllowedPath::new(".dtl", &["meshes"]),
    AllowedPath::new(".egm", &["meshes"]),
    AllowedPath::new(".jpg", &["root"]),
    AllowedPath::new(".hkb", &["meshes"]),
    AllowedPath::new(".hkx", &["meshes"]),
    AllowedPath::new(".lst", &["meshes"]),
    AllowedPath::new(".nif", &["meshes"]),
    AllowedPath::new(".psc", &["scripts", "source"]),
    AllowedPath::new(".tga", &["textures"]),
    AllowedPath::new(".tri", &["meshes"]),
];

/// FO4's Standard files: SSE's, plus `.png` textures (FO4's DX10 BA2 holds DDS
/// only) and `.uvd` visibility data. Spelled out in full because `const`
/// slices cannot be concatenated; keep it in step with [`STANDARD_SSE`].
const STANDARD_FO4: &[AllowedPath] = &[
    AllowedPath::new(".bgem", &["materials"]),
    AllowedPath::new(".bgsm", &["materials"]),
    AllowedPath::new(".bto", &["meshes"]),
    AllowedPath::new(".btr", &["meshes"]),
    AllowedPath::new(".btt", &["meshes"]),
    AllowedPath::new(".cgid", &["grass"]),
    AllowedPath::new(".dlodsettings", &["lodsettings"]),
    AllowedPath::new(".dtl", &["meshes"]),
    AllowedPath::new(".egm", &["meshes"]),
    AllowedPath::new(".jpg", &["root"]),
    AllowedPath::new(".hkb", &["meshes"]),
    AllowedPath::new(".hkx", &["meshes"]),
    AllowedPath::new(".lst", &["meshes"]),
    AllowedPath::new(".nif", &["meshes"]),
    AllowedPath::new(".psc", &["scripts", "source"]),
    AllowedPath::new(".tga", &["textures"]),
    AllowedPath::new(".tri", &["meshes"]),
    AllowedPath::new(".png", &["textures"]),
    AllowedPath::new(".uvd", &["vis"]),
];

/// SSE's (and TES5's) Texture files.
const TEXTURE_SSE: &[AllowedPath] = &[
    AllowedPath::new(".dds", &["textures", "interface"]),
    AllowedPath::new(".png", &["textures"]),
];

/// FO4's Texture files: DDS only, since a DX10 BA2 can hold nothing else.
const TEXTURE_FO4: &[AllowedPath] = &[AllowedPath::new(".dds", &["textures", "interface"])];

/// The Incompressible files, the same for every game.
const INCOMPRESSIBLE: &[AllowedPath] = &[
    AllowedPath::new(".dlstrings", &["strings"]),
    AllowedPath::new(".fuz", &["sound"]),
    AllowedPath::new(".fxp", &["shadersfx"]),
    AllowedPath::new(".gid", &["grass"]),
    AllowedPath::new(".gfx", &["interface"]),
    AllowedPath::new(".hkc", &["meshes"]),
    AllowedPath::new(".hkt", &["meshes"]),
    AllowedPath::new(".hkp", &["meshes"]),
    AllowedPath::new(".ilstrings", &["strings"]),
    AllowedPath::new(".ini", &["meshes"]),
    AllowedPath::new(".lip", &["sound"]),
    AllowedPath::new(".lnk", &["grass"]),
    AllowedPath::new(".lod", &["lodsettings"]),
    AllowedPath::new(".ogg", &["sound"]),
    AllowedPath::new(".pex", &["scripts"]),
    AllowedPath::new(".seq", &["seq"]),
    AllowedPath::new(".strings", &["strings"]),
    AllowedPath::new(".swf", &["interface"]),
    AllowedPath::new(".txt", &["interface", "meshes", "scripts"]),
    AllowedPath::new(".wav", &["sound"]),
    AllowedPath::new(".xml", &["dialogueviews"]),
    AllowedPath::new(".xwm", &["music", "sound"]),
];

/// Default Archive Limit for TES5 and SSE (2000 MiB).
const BSA_MAX_SIZE: u64 = 2000 * 1024 * 1024;
/// Default Archive Limit for FO4 (4000 MiB).
const BA2_MAX_SIZE: u64 = 4000 * 1024 * 1024;
/// The 2 GiB cap on TES5 and SSE BSAs, the practical limit Skyrim loads; no
/// Profile, copied or shipped, packs a BSA past it. FO4's BA2 has no such cap:
/// its 4000 MiB is only the Creation Kit's limit, which users work around.
const BSA_SIZE_CAP: u64 = 2 * 1024 * 1024 * 1024;

/// A Profile's Archive Rules: one game's archive tables with the Profile's
/// Archive Limit.
///
/// The game's tables are public fields so callers can read them. The Archive
/// Limit and the Archive Size Cap are private, read through
/// [`ArchiveRules::archive_limit`] and [`ArchiveRules::size_cap`], so the only
/// way to choose a limit is [`ArchiveRules::for_profile`], which keeps it
/// within the cap.
///
/// No caller outside the crate can build or adjust one by hand:
///
/// ```compile_fail
/// use cao_archive_rules::{ArchiveRules, Game};
/// let uncapped = ArchiveRules { extension: ".bsa", ..ArchiveRules::get(Game::Sse) };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveRules {
    /// The game these rules belong to.
    pub game: Game,
    /// The Archive Limit: the most source bytes one Archive groups together;
    /// split and merge compare against it.
    archive_limit: u64,
    /// The Archive Size Cap: the most bytes one written Archive of this game
    /// may ever take, whatever a Profile asks for; `None` when the container
    /// has no practical limit. [`ArchiveRules::for_profile`] never lets
    /// `archive_limit` past it.
    size_cap: Option<u64>,
    /// The container for Standard and Incompressible Archives, and for merged ones.
    pub format: ArchiveVersion,
    /// The container for Textures Archives; `None` means [`ArchiveRules::format`].
    pub texture_format: Option<ArchiveVersion>,
    /// The name suffix for Standard and Incompressible Archives (`Name - Main.ba2`).
    pub suffix: Option<&'static str>,
    /// The name suffix for Textures Archives (`Name - Textures.bsa`).
    pub texture_suffix: Option<&'static str>,
    /// The Archive extension with its dot: `.bsa` or `.ba2`.
    pub extension: &'static str,
    /// The plugin extensions, in the order Loading Plugin names are tried.
    pub plugin_extensions: &'static [&'static str],
    /// The canonical Dummy Plugin bytes for this game.
    pub dummy_plugin: &'static [u8; 49],
    /// The Standard classification rules.
    pub standard_files: &'static [AllowedPath],
    /// The Texture classification rules.
    pub texture_files: &'static [AllowedPath],
    /// The Incompressible classification rules.
    pub incompressible_files: &'static [AllowedPath],
}

impl ArchiveRules {
    /// The default Archive Rules for `game`, before any profile adjustment:
    /// the same as [`ArchiveRules::for_profile`] with no limit.
    pub fn get(game: Game) -> Self {
        let sse = Self {
            game: Game::Sse,
            archive_limit: BSA_MAX_SIZE,
            size_cap: Some(BSA_SIZE_CAP),
            format: ArchiveVersion::Sse,
            texture_format: Some(ArchiveVersion::Sse),
            suffix: None,
            texture_suffix: Some("Textures"),
            extension: ".bsa",
            plugin_extensions: &[".esl", ".esm", ".esp"],
            dummy_plugin: &dummy::SSE,
            standard_files: STANDARD_SSE,
            texture_files: TEXTURE_SSE,
            incompressible_files: INCOMPRESSIBLE,
        };
        match game {
            Game::Sse => sse,
            Game::Tes5 => Self {
                game: Game::Tes5,
                format: ArchiveVersion::Tes5,
                texture_format: None,
                suffix: None,
                texture_suffix: None,
                plugin_extensions: &[".esm", ".esp"],
                dummy_plugin: &dummy::TES5,
                ..sse
            },
            Game::Fo4 => Self {
                game: Game::Fo4,
                format: ArchiveVersion::Fo4,
                texture_format: Some(ArchiveVersion::Fo4Dx),
                archive_limit: BA2_MAX_SIZE,
                size_cap: None,
                extension: ".ba2",
                suffix: Some("Main"),
                texture_files: TEXTURE_FO4,
                standard_files: STANDARD_FO4,
                dummy_plugin: &dummy::FO4,
                ..sse
            },
        }
    }

    /// A Profile's Archive Rules for `game`: the one way to choose an Archive
    /// Limit.
    ///
    /// `requested_limit` is the Profile's maximum Archive size in whole bytes,
    /// or `None` when it gives none, which takes the game's default (2000 MiB
    /// for TES5 and SSE, 4000 MiB for FO4). Either is clamped to the game's
    /// Archive Size Cap (2 GiB for TES5 and SSE; FO4 has none). The default is
    /// not a floor: a Profile may ask for smaller Archives.
    ///
    /// A requested `0` is taken as it is, an Archive Limit every file is past,
    /// so each file is packed alone; rejecting it is the Profile reader's job.
    pub fn for_profile(game: Game, requested_limit: Option<u64>) -> Self {
        let mut rules = Self::get(game);
        if let Some(limit) = requested_limit {
            rules.archive_limit = limit;
        }
        if let Some(cap) = rules.size_cap {
            rules.archive_limit = rules.archive_limit.min(cap);
        }
        rules
    }

    /// For tests only: `game`'s rules with an Archive Limit of `archive_limit`
    /// and an Archive Size Cap of `size_cap`, neither checked against the
    /// game's own, so a test can reach a cap with small files.
    ///
    /// It ignores the game's Archive Size Cap: `archive_limit` may pass it,
    /// and `size_cap` replaces it, even with `None`. Rules built here can plan
    /// a BSA the game cannot load, so only tests may use them; every other
    /// caller goes through [`ArchiveRules::for_profile`]. Only the
    /// `test-support` feature, enabled from `[dev-dependencies]`, compiles it.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn for_test(game: Game, archive_limit: u64, size_cap: Option<u64>) -> Self {
        Self {
            archive_limit,
            size_cap,
            ..Self::get(game)
        }
    }

    /// The Archive Limit: the most source bytes one Archive groups together.
    /// It only groups files: split and merge give a file past it an Archive
    /// of its own.
    pub fn archive_limit(&self) -> u64 {
        self.archive_limit
    }

    /// The Archive Size Cap: the most bytes one written Archive of this game
    /// may ever take, and the only Archive size that can fail an Asset; `None`
    /// for FO4, whose BA2s have no practical limit.
    pub fn size_cap(&self) -> Option<u64> {
        self.size_cap
    }

    /// Whether this game keeps Textures in their own Archive: its Textures
    /// Archive is written as a different container than its Standard one
    /// (FO4's DX10 BA2 beside its `GNRL` Main BA2), so DDS files can never be
    /// merged into the Standard Archive.
    ///
    /// Archive Finalization and the GUI's "Separate textures BSA" rule both
    /// read this, so they always agree.
    pub fn keeps_textures_separate(&self) -> bool {
        self.version_for(crate::ArchiveType::Textures)
            != self.version_for(crate::ArchiveType::Standard)
    }

    /// The container an Archive of `archive_type` is written as:
    /// `texture_format` (falling back to `format`) for Textures, otherwise
    /// `format`.
    pub fn version_for(&self, archive_type: crate::ArchiveType) -> ArchiveVersion {
        match archive_type {
            crate::ArchiveType::Textures => self.texture_format.unwrap_or(self.format),
            crate::ArchiveType::Standard | crate::ArchiveType::Incompressible => self.format,
        }
    }
}
