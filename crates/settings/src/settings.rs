mod git_settings;
mod into_gpui;
mod keymap_file;
pub mod log_settings;
mod settings_file;
mod settings_store;

pub use settings_macros::RegisterSetting;

pub mod settings_content {
    pub use ::settings_content::*;
}

pub mod fallible_options {
    pub use ::settings_content::{FallibleOption, parse_jsonc};
}

#[doc(hidden)]
pub mod private {
    pub use crate::settings_store::RegisteredSetting;
    pub use inventory;
}

pub use ::settings_content::*;
pub use git_settings::*;
pub use into_gpui::IntoGpui;
pub use keymap_file::{ActionSequence, KeymapFile, KeymapLoadResult};
pub use settings_file::{update_settings_file, watch_config_file};
pub use settings_store::{MigrationStatus, Settings, SettingsLoadResult, SettingsStore};

use gpui::App;
use rust_embed::RustEmbed;
use serde::Serialize;
use std::{borrow::Cow, fmt};

use util::asset_str;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct WorktreeId(usize);

impl WorktreeId {
    pub fn from_usize(handle_id: usize) -> Self {
        Self(handle_id)
    }

    pub fn from_proto(id: u64) -> Self {
        Self(usize::try_from(id).expect("worktree id should fit in usize"))
    }

    pub fn to_proto(self) -> u64 {
        self.0 as u64
    }

    pub fn to_usize(self) -> usize {
        self.0
    }
}

impl fmt::Display for WorktreeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl From<WorktreeId> for usize {
    fn from(value: WorktreeId) -> Self {
        value.0
    }
}

#[derive(RustEmbed)]
#[folder = "../../assets"]
#[include = "settings/*"]
#[include = "keymaps/*"]
#[exclude = "*.DS_Store"]
pub struct SettingsAssets;

pub fn init(cx: &mut App) {
    let store = SettingsStore::new(cx, default_settings());
    cx.set_global(store);
}

pub fn default_settings() -> Cow<'static, str> {
    asset_str::<SettingsAssets>("settings/default.jsonc")
}

pub fn initial_user_settings() -> Cow<'static, str> {
    asset_str::<SettingsAssets>("settings/initial_user.jsonc")
}

pub fn load_default_keymap(cx: &mut App) {
    #[cfg(target_os = "linux")]
    let asset_path = "keymaps/default_linux.jsonc";

    #[cfg(target_os = "macos")]
    let asset_path = "keymaps/default_macos.jsonc";

    #[cfg(target_os = "windows")]
    let asset_path = "keymaps/default_windows.jsonc";

    let key_bindings = KeymapFile::load_asset(asset_path, cx).expect("default keymap should load");
    cx.bind_keys(key_bindings);
}

pub fn initial_user_keymap() -> Cow<'static, str> {
    asset_str::<SettingsAssets>("keymaps/initial_user.jsonc")
}
