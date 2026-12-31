//! Pictures that identify saved hosts in the hosts list and on the tabs they open.

use enum_iterator::Sequence;
use serde::de::IntoDeserializer as _;
use serde::de::value::StrDeserializer;
use serde::{Deserialize, Deserializer, Serialize};
use warp_core::ui::Icon;
use warp_core::ui::theme::Fill;
use warpui::assets::asset_cache::AssetSource;
use warpui::elements::{CacheOption, CornerRadius, Element, Image, Radius};

/// A built-in icon a host can be shown with. The serialized names are what the hosts file stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Sequence)]
#[serde(rename_all = "kebab-case")]
pub enum HostIcon {
    Server,
    Computer,
    Cloud,
    Globe,
    Linux,
    Ubuntu,
    Debian,
    Arch,
    Kali,
    Apple,
    Windows,
    Aws,
    Docker,
    Github,
    Key,
    Gear,
    Code,
    Bug,
    Rocket,
    Lightning,
    Team,
    Gamepad,
    Stars,
    Warning,
}

impl HostIcon {
    pub const DEFAULT: HostIcon = HostIcon::Server;

    pub fn icon(self) -> Icon {
        match self {
            HostIcon::Server => Icon::Terminal,
            HostIcon::Computer => Icon::Laptop,
            HostIcon::Cloud => Icon::Cloud,
            HostIcon::Globe => Icon::Globe,
            HostIcon::Linux => Icon::Linux,
            HostIcon::Ubuntu => Icon::Ubuntu,
            HostIcon::Debian => Icon::Debian,
            HostIcon::Arch => Icon::Arch,
            HostIcon::Kali => Icon::Kali,
            HostIcon::Apple => Icon::Apple,
            HostIcon::Windows => Icon::Powershell,
            HostIcon::Aws => Icon::Aws,
            HostIcon::Docker => Icon::Docker,
            HostIcon::Github => Icon::Github,
            HostIcon::Key => Icon::Key,
            HostIcon::Gear => Icon::Gear,
            HostIcon::Code => Icon::Code2,
            HostIcon::Bug => Icon::Bug,
            HostIcon::Rocket => Icon::Rocket,
            HostIcon::Lightning => Icon::Lightning,
            HostIcon::Team => Icon::Users,
            HostIcon::Gamepad => Icon::GamingPad,
            HostIcon::Stars => Icon::Stars,
            HostIcon::Warning => Icon::AlertTriangle,
        }
    }

    /// The name shown when hovering the icon in the picker.
    pub fn label(self) -> &'static str {
        match self {
            HostIcon::Server => "Server",
            HostIcon::Computer => "Computer",
            HostIcon::Cloud => "Cloud",
            HostIcon::Globe => "Website",
            HostIcon::Linux => "Linux",
            HostIcon::Ubuntu => "Ubuntu",
            HostIcon::Debian => "Debian",
            HostIcon::Arch => "Arch Linux",
            HostIcon::Kali => "Kali Linux",
            HostIcon::Apple => "macOS",
            HostIcon::Windows => "Windows",
            HostIcon::Aws => "AWS",
            HostIcon::Docker => "Docker",
            HostIcon::Github => "GitHub",
            HostIcon::Key => "Key",
            HostIcon::Gear => "Gear",
            HostIcon::Code => "Code",
            HostIcon::Bug => "Testing",
            HostIcon::Rocket => "Deployment",
            HostIcon::Lightning => "Fast",
            HostIcon::Team => "Team",
            HostIcon::Gamepad => "Game server",
            HostIcon::Stars => "Favorite",
            HostIcon::Warning => "Production",
        }
    }
}

/// Reads an optional icon name, treating names this version doesn't know as no icon so a hosts
/// file written by hand or by a newer version still loads.
pub(super) fn deserialize_lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<HostIcon>, D::Error> {
    let Some(name) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let name: StrDeserializer<'_, serde::de::value::Error> = name.as_str().into_deserializer();
    Ok(HostIcon::deserialize(name).ok())
}

/// How a host is pictured. Serialized into the tabs it opens so restored tabs keep it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAvatar {
    Icon(HostIcon),
    /// The path of an image file the user chose.
    Image(String),
}

impl Default for HostAvatar {
    fn default() -> Self {
        HostAvatar::Icon(HostIcon::DEFAULT)
    }
}

impl HostAvatar {
    /// Renders the avatar to fill its constraints, tinting icons with `color`. An image that can't
    /// be loaded is shown as the default icon.
    pub fn render(&self, color: Fill) -> Box<dyn Element> {
        match self {
            HostAvatar::Icon(icon) => icon.icon().to_warpui_icon(color).finish(),
            HostAvatar::Image(path) => Image::new(
                AssetSource::LocalFile {
                    path: path.clone(),
                    content_version: None,
                },
                CacheOption::BySize,
            )
            .contain()
            .with_corner_radius(CornerRadius::with_all(Radius::Pixels(3.)))
            .on_load_failure(HostIcon::DEFAULT.icon().to_warpui_icon(color).finish())
            .finish(),
        }
    }
}

#[cfg(test)]
#[path = "host_icon_tests.rs"]
mod tests;
