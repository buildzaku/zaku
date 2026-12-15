use gpui::Action;
use schemars::JsonSchema;
use serde::Deserialize;

/// Open the settings of the project, or of a folder when one is given, on the given tab.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = project_config_editor)]
#[serde(deny_unknown_fields)]
pub struct OpenSettingsAt {
    #[serde(default)]
    pub folder: Option<String>,
    pub tab: ProjectConfigEditorTab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectConfigEditorTab {
    Variables,
    Authorization,
    Settings,
}
