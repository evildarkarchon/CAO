//! The settings model of a profile's `profile.ini`: the game it targets and what
//! each Asset Kind may do under it.

use cao_archive_rules::{ArchiveRules, Game};
use cao_core::routing::{ProfileCapabilities, ProfileCapability};

use crate::archive_size::ArchiveSize;
use crate::closed::{self, ClosedSet};
use crate::error::ProfileError;
use crate::ini::{IniFile, Value};
use crate::mesh::{MeshFileVersion, MeshStreamVersion, MeshUserVersion};
use crate::texture::{TextureFormat, UnwantedFormat};

/// The games a Profile may name in `[BSA] bsaGame`, mapped to
/// [`cao_archive_rules::Game`] using the profile INI numbering (3 = TES5,
/// 4 = SSE, 5 = FO4).
///
/// Only these three exist because `cao-archive-rules` has Archive Rules only
/// for them; any other number is refused with [`ProfileError::UnsupportedValue`]
/// rather than packed by another game's rules.
impl ClosedSet for Game {
    const ALL: &'static [Self] = &[Self::Tes5, Self::Sse, Self::Fo4];

    /// The `bsaGame` number written to `profile.ini`.
    fn number(self) -> u32 {
        match self {
            Self::Tes5 => 3,
            Self::Sse => 4,
            Self::Fo4 => 5,
        }
    }

    /// The stored number with its game's name, since a number such as `4` alone
    /// does not say which game it is.
    fn describe(self) -> String {
        let name = match self {
            Self::Tes5 => "Skyrim LE",
            Self::Sse => "Skyrim SE",
            Self::Fo4 => "Fallout 4",
        };
        format!("{} ({name})", self.number())
    }
}

/// A profile's `profile.ini`: the per-game settings for a profile.
///
/// Bools read with `QVariant`'s conversions, so a missing one is `false`, never a
/// default, and a missing maximum Archive size is not given; `bsaGame`, each
/// Mesh Target axis, and the Texture format are closed sets ([`crate::ClosedSet`])
/// that `0` is outside, so a missing one is unreadable. Keys this model does not
/// hold, such as the dead `[Animations] animationFormat` (deviation 10), are
/// never read and survive a save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSettings {
    /// The Profile Capability for Archive extraction and creation
    /// (`[BSA] bsaEnabled`); the GUI enables its Archives tab from it.
    pub bsa_enabled: bool,
    /// The largest uncompressed Archive to create, in whole bytes
    /// (`[BSA] maxBsaUncompressedSize`), or not given when the key is missing.
    /// [`ProfileSettings::archive_rules`] turns this into the Profile's
    /// Archive Limit via [`ArchiveRules::for_profile`], applying the game's
    /// default when not given and clamping to the game's Archive Size Cap.
    pub max_bsa_uncompressed_size: ArchiveSize,
    /// The game whose archive naming, versions and Loading Plugin rules apply
    /// (`[BSA] bsaGame`).
    pub bsa_game: Game,
    /// The Profile Capability for Mesh optimization (`[Meshes] meshesEnabled`).
    pub meshes_enabled: bool,
    /// The NIF file version Meshes are written as (`[Meshes] meshesFileVersion`),
    /// one axis of the Mesh Target.
    pub meshes_file_version: MeshFileVersion,
    /// The NIF stream version Meshes are written with (`[Meshes] meshesStream`),
    /// one axis of the Mesh Target.
    pub meshes_stream: MeshStreamVersion,
    /// The NIF user version Meshes are written with (`[Meshes] meshesUser`), one
    /// axis of the Mesh Target.
    pub meshes_user: MeshUserVersion,
    /// The Profile Capability for Animation optimization
    /// (`[Animations] animationsEnabled`).
    pub animations_enabled: bool,
    /// The Profile Capability for Texture optimization and conversion
    /// (`[Textures] texturesEnabled`).
    pub textures_enabled: bool,
    /// The format Textures are compressed to (`[Textures] texturesFormat`), one
    /// part of the Texture Target.
    pub textures_format: TextureFormat,
    /// Whether TGA Textures are converted to DDS.
    pub textures_convert_tga: bool,
    /// The formats a Texture is converted away from
    /// (`[Textures] texturesUnwantedFormats`), the other part of the Texture
    /// Target: in the user's order, each listed once.
    pub textures_unwanted_formats: Vec<UnwantedFormat>,
    /// Whether interface Textures are compressed. Not part of the Texture
    /// Target: it decides which Textures are compressed, not what they become.
    pub textures_compress_interface: bool,
}

impl ProfileSettings {
    /// Reads the model from `profile.ini`. Bools keep `QVariant`'s lenient
    /// reading (a missing key is `false`), while every value with a closed set
    /// or a unit is checked, so a value CAO cannot act on makes the Profile
    /// unreadable instead of being replaced on the next save.
    ///
    /// # Errors
    /// [`ProfileError::UnsupportedValue`] when `bsaGame`, a Mesh Target axis, or
    /// the Texture format is outside its closed set or missing, or an unwanted
    /// format is outside its closed set.
    ///
    /// The maximum Archive size is also [`ProfileError::UnsupportedValue`] when
    /// it is neither a number of bytes nor a size with a unit, is `0`, or does
    /// not fit in whole bytes: see [`ArchiveSize`].
    pub(crate) fn read(ini: &IniFile) -> Result<Self, ProfileError> {
        Ok(Self {
            bsa_enabled: ini.value("BSA/bsaEnabled").to_bool(),
            max_bsa_uncompressed_size: ArchiveSize::read(ini, "BSA/maxBsaUncompressedSize")?,
            bsa_game: closed::read(ini, "BSA/bsaGame")?,
            meshes_enabled: ini.value("Meshes/meshesEnabled").to_bool(),
            meshes_file_version: closed::read(ini, "Meshes/meshesFileVersion")?,
            meshes_stream: closed::read(ini, "Meshes/meshesStream")?,
            meshes_user: closed::read(ini, "Meshes/meshesUser")?,
            animations_enabled: ini.value("Animations/animationsEnabled").to_bool(),
            textures_enabled: ini.value("Textures/texturesEnabled").to_bool(),
            textures_format: closed::read(ini, "Textures/texturesFormat")?,
            textures_convert_tga: ini.value("Textures/texturesConvertTga").to_bool(),
            textures_unwanted_formats: closed::read_list(ini, "Textures/texturesUnwantedFormats")?,
            textures_compress_interface: ini.value("Textures/texturesCompressInterface").to_bool(),
        })
    }

    /// Writes the model into `profile.ini` in the shipped files' key order, so a
    /// missing key is appended in its section where QSettings appends it. Keys
    /// the model does not hold are left alone.
    pub(crate) fn write(&self, ini: &mut IniFile) {
        ini.set("BSA/bsaEnabled", self.bsa_enabled);
        self.max_bsa_uncompressed_size
            .write(ini, "BSA/maxBsaUncompressedSize");
        ini.set("BSA/bsaGame", self.bsa_game.number());

        ini.set("Meshes/meshesEnabled", self.meshes_enabled);
        ini.set(
            "Meshes/meshesFileVersion",
            self.meshes_file_version.number(),
        );
        ini.set("Meshes/meshesStream", self.meshes_stream.number());
        ini.set("Meshes/meshesUser", self.meshes_user.number());

        ini.set("Animations/animationsEnabled", self.animations_enabled);

        let formats: Vec<u32> = self
            .textures_unwanted_formats
            .iter()
            .map(|format| format.number())
            .collect();
        ini.set("Textures/texturesEnabled", self.textures_enabled);
        ini.set("Textures/texturesFormat", self.textures_format.number());
        ini.set("Textures/texturesConvertTga", self.textures_convert_tga);
        ini.set(
            "Textures/texturesUnwantedFormats",
            Value::int_list(&formats),
        );
        ini.set(
            "Textures/texturesCompressInterface",
            self.textures_compress_interface,
        );
    }

    /// The Profile's Archive Rules: its game's archive tables with its Archive
    /// Limit, using `max_bsa_uncompressed_size` or the game's default when it
    /// gives none, never past the game's Archive Size Cap.
    pub fn archive_rules(&self) -> ArchiveRules {
        ArchiveRules::for_profile(self.bsa_game, self.max_bsa_uncompressed_size.requested())
    }

    /// The Profile Capabilities these settings declare, with the Archive
    /// extension derived from [`ProfileSettings::archive_rules`] so routing
    /// and Archive work always agree on the same `ProfileSettings`.
    pub fn capabilities(&self) -> ProfileCapabilities {
        let archive_rules = self.archive_rules();
        let textures = self.textures_enabled;
        let meshes = self.meshes_enabled;
        let archives = self.bsa_enabled;
        let supported = [
            (textures, ProfileCapability::NativeTextureOptimization),
            (textures, ProfileCapability::ConvertibleTextureConversion),
            (meshes, ProfileCapability::StandardMeshOptimization),
            (meshes, ProfileCapability::TerrainMeshOptimization),
            (
                self.animations_enabled,
                ProfileCapability::AnimationOptimization,
            ),
            (archives, ProfileCapability::ArchiveExtraction),
            // Reference maintenance belongs to Texture conversion.
            (textures, ProfileCapability::MeshReferenceMaintenance),
            (archives, ProfileCapability::ArchiveCreation),
        ];
        let capabilities: Vec<_> = supported
            .into_iter()
            .filter(|(supported, _)| *supported)
            .map(|(_, capability)| capability)
            .collect();
        ProfileCapabilities::define(archive_rules.extension, &capabilities)
    }
}
