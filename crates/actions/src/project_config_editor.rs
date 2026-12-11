use gpui::Action;
use schemars::JsonSchema;
use serde::Deserialize;

/// Open the authorization settings of the project, or of a folder when one is given.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = project_config_editor)]
#[serde(deny_unknown_fields)]
pub struct OpenAuthorizationSettings {
    #[serde(default)]
    pub folder: Option<String>,
}
