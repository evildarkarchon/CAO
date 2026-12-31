//! The model of `profiles/common.ini`: the settings shared by every profile,
//! including which profile is selected.

use crate::ini::IniFile;

/// `profiles/common.ini`, the layer above the profiles: the profile the GUI last
/// selected, and the GUI's own preferences. Every key is a root key under
/// `[General]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommonSettings {
    /// The selected profile's name (`profile`). It may name a profile that no longer
    /// exists; [`crate::Profiles::resolve`] falls back to SSE for that.
    pub profile: String,
    /// `bShowAdvancedSettings`.
    pub show_advanced_settings: bool,
    /// `bDarkMode`. A missing key reads as `true` (dark theme by default).
    pub dark_mode: bool,
    /// `showTutorial`. A missing key reads as `true`.
    pub show_tutorial: bool,
    /// `notFirstStart`: whether the welcome message has been shown.
    pub not_first_start: bool,
}

impl CommonSettings {
    /// Reads the model from `common.ini`. A missing file reads like an empty one.
    pub(crate) fn read(ini: &IniFile) -> Self {
        Self {
            profile: ini.value("profile").to_qstring(),
            show_advanced_settings: ini.value("bShowAdvancedSettings").to_bool(),
            // Dark by default: a missing key reads as `true`, while an explicit
            // `false` is still honoured.
            dark_mode: ini.get("bDarkMode").is_none_or(|value| value.to_bool()),
            // Show the tutorial by default when the key is missing.
            show_tutorial: ini.get("showTutorial").is_none_or(|value| value.to_bool()),
            not_first_start: ini.value("notFirstStart").to_bool(),
        }
    }

    /// Writes the model into `common.ini` in the shipped file's key order. Keys the
    /// model does not hold are left alone.
    pub(crate) fn write(&self, ini: &mut IniFile) {
        ini.set("profile", self.profile.as_str());
        ini.set("bShowAdvancedSettings", self.show_advanced_settings);
        ini.set("bDarkMode", self.dark_mode);
        ini.set("showTutorial", self.show_tutorial);
        ini.set("notFirstStart", self.not_first_start);
    }
}
