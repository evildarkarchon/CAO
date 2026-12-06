//! The one place a Profile becomes run facts.
//!
//! From a Profile's settings (`profile.ini`), this module derives its Archive
//! Rules (`cao-archive-rules`'s [`ArchiveRules`], built once per read), its
//! Profile Capabilities with the Archive extension those rules write, and the
//! backend's `TextureProfile` (its per-run texture settings) and Mesh Target.
//! Preparing compiles a run's routing and builds its Toolset and work from
//! these, and the GUI gates its asset tabs from the same Profile
//! Capabilities, so the two never disagree about what a Profile supports.

use cao_archive_rules::ArchiveRules;
use cao_core::routing::{ProfileCapabilities, ProfileCapability};
use cao_profiles::{ClosedSet, ProfileSettings};
use directxtex::DXGI_FORMAT;
use nifly_sys::NifVersion;

use crate::textures::TextureProfile;

/// A Profile's Archive Rules: its game's tables with its Archive Limit, its
/// `maxBsaUncompressedSize` or the game's default when it gives none, never
/// past the game's Archive Size Cap (see [`ArchiveRules::for_profile`]).
///
/// Build it once per Profile read and derive every Archive fact from that
/// one value: a run takes it with its Profile Capabilities from
/// [`rules_and_capabilities`], and hands it directly to
/// [`RunToolset::new`](cao_core::run::RunToolset::new), so Archive Finalization
/// and the Archive extension the capabilities declare cannot disagree.
pub(crate) fn archive_rules(settings: &ProfileSettings) -> ArchiveRules {
    ArchiveRules::for_profile(
        settings.bsa_game,
        settings.max_bsa_uncompressed_size.requested(),
    )
}

/// A profile's [`archive_rules`] and the Profile Capabilities its settings
/// declare, built from that one rules value, so the capabilities' Archive
/// extension is the one those rules write. A run hands the rules to its
/// Toolset and compiles its routing from the capabilities.
pub(crate) fn rules_and_capabilities(
    settings: &ProfileSettings,
) -> (ArchiveRules, ProfileCapabilities) {
    let rules = archive_rules(settings);
    let capabilities = capabilities_with(settings, &rules);
    (rules, capabilities)
}

/// The Profile Capabilities a profile's settings declare, with the Archive
/// extension its Archive Rules write; for a caller, such as the GUI's asset
/// tabs, that needs no rules of its own.
pub fn profile_capabilities(settings: &ProfileSettings) -> ProfileCapabilities {
    rules_and_capabilities(settings).1
}

/// The Profile Capabilities `settings` declare, with the Archive extension
/// `archive_rules` write. This is the one place profile settings become
/// capabilities; it is private so every caller gets `archive_rules` from
/// [`rules_and_capabilities`], and so from the same `settings`.
fn capabilities_with(
    settings: &ProfileSettings,
    archive_rules: &ArchiveRules,
) -> ProfileCapabilities {
    let textures = settings.textures_enabled;
    let meshes = settings.meshes_enabled;
    let archives = settings.bsa_enabled;
    let supported = [
        (textures, ProfileCapability::NativeTextureOptimization),
        (textures, ProfileCapability::ConvertibleTextureConversion),
        (meshes, ProfileCapability::StandardMeshOptimization),
        (meshes, ProfileCapability::TerrainMeshOptimization),
        (
            settings.animations_enabled,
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

/// The profile's Texture settings, as the texture optimizer takes them: its
/// Texture Target (`texturesFormat`, `texturesUnwantedFormats`) and whether
/// interface Textures are compressed (`texturesCompressInterface`).
///
/// Each Texture Target member's stored number is its `DXGI_FORMAT` value, so
/// every member maps to the format of that number.
pub(crate) fn texture_profile(settings: &ProfileSettings) -> TextureProfile {
    TextureProfile {
        format: DXGI_FORMAT::from(settings.textures_format.number()),
        unwanted_formats: settings
            .textures_unwanted_formats
            .iter()
            .map(|format| DXGI_FORMAT::from(format.number()))
            .collect(),
        compress_interface: settings.textures_compress_interface,
    }
}

/// The version a profile writes Meshes as: its Mesh Target (`meshesFileVersion`,
/// `meshesUser`, `meshesStream`), which nifly takes through `SetFile`, `SetUser`
/// and `SetStream`.
///
/// Each axis is a closed set whose stored number is nifly's own (the file
/// version is `NiFileVersion`'s value), so every member maps to its number.
pub(crate) fn mesh_target(settings: &ProfileSettings) -> NifVersion {
    NifVersion {
        file: settings.meshes_file_version.number(),
        user: settings.meshes_user.number(),
        stream: settings.meshes_stream.number(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use cao_profiles::{
        ClosedSet, MeshFileVersion, MeshStreamVersion, MeshUserVersion, ProfileSettings, Profiles,
        TextureFormat, UnwantedFormat,
    };
    use nifly_sys::NifVersion;

    use super::{mesh_target, texture_profile};

    /// The repository root holding the shipped `profiles/` directory.
    fn shipped_profiles() -> Profiles {
        let repository = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
        Profiles::new(repository)
    }

    /// The shipped SSE Profile's settings, read from the repository's `profiles/`.
    fn shipped_sse() -> ProfileSettings {
        shipped_profiles().open("SSE").load_settings().unwrap()
    }

    #[test]
    fn every_texture_format_maps_to_the_dxgi_format_of_its_name() {
        let mut settings = shipped_sse();
        for &format in TextureFormat::ALL {
            settings.textures_format = format;

            let profile = texture_profile(&settings);

            // DirectXTex names each `DXGI_FORMAT` in its `Debug` output, so this
            // checks the stored number against DirectXTex's own table.
            assert_eq!(
                format!("{:?}", profile.format),
                format!("DXGI_FORMAT_{}", format.name())
            );
        }
    }

    #[test]
    fn every_unwanted_format_maps_to_the_dxgi_format_of_its_name_in_the_users_order() {
        let mut settings = shipped_sse();
        settings.textures_unwanted_formats = UnwantedFormat::ALL.iter().rev().copied().collect();

        let profile = texture_profile(&settings);

        let mapped: Vec<String> = profile
            .unwanted_formats
            .iter()
            .map(|format| format!("{format:?}"))
            .collect();
        let named: Vec<String> = settings
            .textures_unwanted_formats
            .iter()
            .map(|format| format!("DXGI_FORMAT_{}", format.name()))
            .collect();
        assert_eq!(mapped, named);
    }

    #[test]
    fn each_shipped_profiles_mesh_target_is_its_games_nifly_version() {
        let profiles = shipped_profiles();
        for (name, expected) in [
            ("TES5", NifVersion::SK),
            ("SSE", NifVersion::SSE),
            ("FO4", NifVersion::FO4),
        ] {
            let settings = profiles.open(name).load_settings().unwrap();
            assert_eq!(mesh_target(&settings), expected, "{name}");
        }

        // Oblivion's numbers, which no shipped Profile uses.
        let oblivion = ProfileSettings {
            meshes_file_version: MeshFileVersion::V20_0_0_5,
            meshes_user: MeshUserVersion::V11,
            meshes_stream: MeshStreamVersion::V82,
            ..profiles.open("SSE").load_settings().unwrap()
        };
        assert_eq!(
            mesh_target(&oblivion),
            NifVersion {
                file: 0x1400_0005,
                user: 11,
                stream: 82,
            }
        );
    }
}
