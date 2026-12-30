//! Native target adapters from a Profile's `profile.ini` settings.
//!
//! Pure-Rust Archive Rules, Profile Capabilities, and Selected Profile assembly
//! live in `cao-profiles`. This module keeps only the native conversions to
//! DirectXTex's `TextureProfile` (`DXGI_FORMAT`) and nifly's Mesh Target
//! (`NifVersion`), so the texture and mesh implementations stay free of
//! `cao-profiles` imports.

use cao_profiles::{ClosedSet, ProfileSettings};
use directxtex::DXGI_FORMAT;
use nifly_sys::NifVersion;

use crate::textures::TextureProfile;

/// The profile's Texture Target (`texturesFormat`, `texturesUnwantedFormats`)
/// and interface-compression rule (`texturesCompressInterface`), as the
/// texture optimizer takes them.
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
