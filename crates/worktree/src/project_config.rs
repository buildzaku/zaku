use anyhow::anyhow;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    borrow::Borrow,
    collections::HashMap,
    hash::{BuildHasher, Hash},
    iter,
    ops::Range,
    sync::Arc,
};
use strum::EnumIter;

use path::RelPath;
use util::debug_panic;

use crate::{RequestAuth, RequestSettings, SCHEMA_VERSION};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFileKind {
    Project,
    Environment(String),
    Folder(Arc<RelPath>),
}

impl ConfigFileKind {
    pub fn for_path(path: &RelPath) -> Option<Self> {
        if path == path::project_config_file_relative_path() {
            return Some(Self::Project);
        }

        if path.parent() == Some(path::project_environments_folder_relative_path())
            && path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"))
        {
            return path
                .file_stem()
                .map(|name| Self::Environment(name.to_string()));
        }

        let folder_file_relative_path = path::project_folder_file_relative_path();
        let folder = path
            .ancestors()
            .nth(folder_file_relative_path.component_count())?;
        let is_folder_file = !folder.is_empty()
            && !folder
                .components()
                .any(|component| component == path::project_config_folder_name())
            && &*folder.join(folder_file_relative_path) == path;
        is_folder_file.then(|| Self::Folder(folder.into()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFileType {
    Project,
    Environment,
    Folder,
}

impl ConfigFileType {
    pub fn for_path(path: &RelPath) -> Option<Self> {
        match ConfigFileKind::for_path(path)? {
            ConfigFileKind::Project => Some(Self::Project),
            ConfigFileKind::Environment(_) => Some(Self::Environment),
            ConfigFileKind::Folder(_) => Some(Self::Folder),
        }
    }

    pub fn parse(self, contents: &str) -> ConfigFileState {
        let config_file = match self {
            Self::Project => parse_config_file(contents).map(ConfigFile::Project),
            Self::Environment => parse_config_file(contents).map(ConfigFile::Environment),
            Self::Folder => parse_config_file(contents).map(ConfigFile::Folder),
        };

        match config_file {
            Ok(config_file) => ConfigFileState::Parsed(config_file),
            Err(error) => ConfigFileState::Invalid(error.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFileState {
    Parsed(ConfigFile),
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ConfigFile {
    Project(ProjectFile),
    Environment(EnvironmentFile),
    Folder(FolderFile),
}

impl ConfigFile {
    pub fn variables(&self) -> &[Variable] {
        match self {
            Self::Project(project_file) => &project_file.request.variables,
            Self::Environment(environment_file) => &environment_file.environment.variables,
            Self::Folder(folder_file) => &folder_file.request.variables,
        }
    }

    pub fn set_variables(&mut self, variables: Vec<Variable>) {
        match self {
            Self::Project(project_file) => project_file.request.variables = variables,
            Self::Environment(environment_file) => {
                environment_file.environment.variables = variables;
            }
            Self::Folder(folder_file) => folder_file.request.variables = variables,
        }
    }

    pub fn auth(&self) -> Option<&RequestAuth> {
        match self {
            Self::Project(project_file) => project_file.request.auth.as_ref(),
            Self::Environment(_) => None,
            Self::Folder(folder_file) => folder_file.request.auth.as_ref(),
        }
    }

    pub fn set_auth(&mut self, auth: Option<RequestAuth>) {
        match self {
            Self::Project(project_file) => project_file.request.auth = auth,
            Self::Environment(_) => debug_panic!("environment files have no auth"),
            Self::Folder(folder_file) => folder_file.request.auth = auth,
        }
    }

    pub fn settings(&self) -> Option<&RequestSettings> {
        match self {
            Self::Project(project_file) => project_file.request.settings.as_ref(),
            Self::Environment(_) => None,
            Self::Folder(folder_file) => folder_file.request.settings.as_ref(),
        }
    }

    pub fn set_settings(&mut self, settings: Option<RequestSettings>) {
        match self {
            Self::Project(project_file) => project_file.request.settings = settings,
            Self::Environment(_) => debug_panic!("environment files have no settings"),
            Self::Folder(folder_file) => folder_file.request.settings = settings,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectFile {
    pub meta: ConfigFileMeta,
    #[serde(default)]
    pub request: RequestSection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderFile {
    pub meta: ConfigFileMeta,
    #[serde(default)]
    pub request: RequestSection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentFile {
    pub meta: ConfigFileMeta,
    #[serde(default)]
    pub environment: EnvironmentSection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFileMeta {
    pub version: u32,
}

impl Default for ConfigFileMeta {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<RequestAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<RequestSettings>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<Variable>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<EnvironmentColor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<Variable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "util::serde::is_false")]
    pub disabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, EnumIter)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentColor {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl EnvironmentColor {
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
        }
    }
}

pub fn parse_config_file<T: DeserializeOwned>(contents: &str) -> anyhow::Result<T> {
    toml::from_str(contents).map_err(|error| {
        let message = error.message();
        // Display includes a source snippet; a single line reads better in toasts and logs.
        match error.span().and_then(|span| contents.get(..span.start)) {
            Some(contents_before_error) => {
                let line = contents_before_error.matches('\n').count() + 1;
                let column = contents_before_error
                    .chars()
                    .rev()
                    .take_while(|character| *character != '\n')
                    .count()
                    + 1;
                anyhow!("{message} at line {line} column {column}")
            }
            None => anyhow!("{message}"),
        }
    })
}

pub fn is_variable_name_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
}

pub fn variable_ranges_in_str(text: &str) -> impl Iterator<Item = (Range<usize>, &str)> {
    let mut rest = text;
    iter::from_fn(move || {
        while let Some((_, after_braces)) = rest.split_once("{{") {
            let (name, after_name) = after_braces.split_once('}')?;
            if name.is_empty() {
                rest = after_braces;
                continue;
            }
            // Every `{{` before this `}` would end at it too, so skip them instead of rescanning.
            let Some(remainder) = after_name.strip_prefix('}') else {
                rest = after_name;
                continue;
            };

            let start = text.len() - after_braces.len() - "{{".len();
            let end = text.len() - remainder.len();
            rest = remainder;
            return Some((start..end, name));
        }
        None
    })
}

pub fn substitute_variables_in_str(
    text: &str,
    variables: &HashMap<impl Borrow<str> + Eq + Hash, impl AsRef<str>, impl BuildHasher>,
) -> String {
    fn inner<'a>(
        text: &str,
        variables: &'a HashMap<impl Borrow<str> + Eq + Hash, impl AsRef<str>, impl BuildHasher>,
        resolving_names: &mut Vec<&'a str>,
    ) -> String {
        let mut substituted_text = String::with_capacity(text.len());
        let mut substituted_end = 0;
        for (range, name) in self::variable_ranges_in_str(text) {
            substituted_text.push_str(
                text.get(substituted_end..range.start)
                    .expect("variable range should be on char boundary"),
            );
            match variables.get_key_value(name) {
                // Self-referencing variables stay literal instead of recursing forever.
                Some((name, value)) if !resolving_names.contains(&name.borrow()) => {
                    resolving_names.push(name.borrow());
                    substituted_text.push_str(&inner(value.as_ref(), variables, resolving_names));
                    resolving_names.pop();
                }
                _ => {
                    substituted_text.push_str("{{");
                    substituted_text.push_str(name);
                    substituted_text.push_str("}}");
                }
            }
            substituted_end = range.end;
        }
        substituted_text.push_str(
            text.get(substituted_end..)
                .expect("variable range should be on char boundary"),
        );
        substituted_text
    }

    inner(text, variables, &mut Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    use indoc::indoc;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_parse_config_file_into_project_file() {
        let project_file = parse_config_file::<ProjectFile>(indoc! {r#"
            [meta]
            version = 1

            [request]
            variables = [{ name = "base_url", value = "https://api.zaku.dev" }]
        "#})
        .unwrap();
        assert_eq!(
            project_file,
            ProjectFile {
                meta: ConfigFileMeta {
                    version: SCHEMA_VERSION,
                },
                request: RequestSection {
                    auth: None,
                    settings: None,
                    variables: vec![Variable {
                        name: "base_url".to_string(),
                        value: "https://api.zaku.dev".to_string(),
                        disabled: false,
                    }],
                },
            }
        );

        let project_file = parse_config_file::<ProjectFile>(indoc! {"
            [meta]
            version = 1
        "})
        .unwrap();
        assert_eq!(project_file, ProjectFile::default());
    }

    #[test]
    fn test_parse_config_file_into_folder_file() {
        let folder_file = parse_config_file::<FolderFile>(indoc! {r#"
            [meta]
            version = 1

            [request]
            variables = [{ name = "user_id", value = "1" }]
        "#})
        .unwrap();
        assert_eq!(
            folder_file,
            FolderFile {
                meta: ConfigFileMeta {
                    version: SCHEMA_VERSION,
                },
                request: RequestSection {
                    auth: None,
                    settings: None,
                    variables: vec![Variable {
                        name: "user_id".to_string(),
                        value: "1".to_string(),
                        disabled: false,
                    }],
                },
            }
        );

        let folder_file = parse_config_file::<FolderFile>(indoc! {"
            [meta]
            version = 1
        "})
        .unwrap();
        assert_eq!(folder_file, FolderFile::default());
    }

    #[test]
    fn test_parse_config_file_into_environment_file() {
        let environment_file = parse_config_file::<EnvironmentFile>(indoc! {r#"
            [meta]
            version = 1

            [environment]
            color = "green"
            variables = [
              { name = "base_url", value = "http://localhost:8000" },
              { name = "channel", value = "beta", disabled = true }
            ]
        "#})
        .unwrap();
        assert_eq!(
            environment_file,
            EnvironmentFile {
                meta: ConfigFileMeta {
                    version: SCHEMA_VERSION,
                },
                environment: EnvironmentSection {
                    color: Some(EnvironmentColor::Green),
                    variables: vec![
                        Variable {
                            name: "base_url".to_string(),
                            value: "http://localhost:8000".to_string(),
                            disabled: false,
                        },
                        Variable {
                            name: "channel".to_string(),
                            value: "beta".to_string(),
                            disabled: true,
                        },
                    ],
                },
            }
        );

        let environment_file = parse_config_file::<EnvironmentFile>(indoc! {"
            [meta]
            version = 1
        "})
        .unwrap();
        assert_eq!(environment_file, EnvironmentFile::default());
    }

    #[test]
    fn test_parse_config_file_reports_error_location() {
        let error = parse_config_file::<ProjectFile>(indoc! {r#"
            [meta]
            version = 1

            [request]
            variables = [{ name = "city", value = "Zürich", disabled = "true" }]
        "#})
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            r#"invalid type: string "true", expected a boolean at line 5 column 60"#
        );

        let error = parse_config_file::<ProjectFile>("").unwrap_err();
        assert_eq!(error.to_string(), "missing field `meta` at line 1 column 1");
    }

    #[test]
    fn test_variable_ranges_in_str() {
        assert_eq!(
            variable_ranges_in_str("{{base_url}}/users/{{user_id}}").collect::<Vec<_>>(),
            vec![(0..12, "base_url"), (19..30, "user_id")]
        );
        assert_eq!(
            variable_ranges_in_str("{{ host }}").collect::<Vec<_>>(),
            vec![(0..10, " host ")]
        );

        assert_eq!(
            variable_ranges_in_str("https://{{host").collect::<Vec<_>>(),
            vec![]
        );
        assert_eq!(
            variable_ranges_in_str("{{host}/{{user_id}}").collect::<Vec<_>>(),
            vec![(8..19, "user_id")]
        );
        assert_eq!(
            variable_ranges_in_str("{{}}/{{host}}").collect::<Vec<_>>(),
            vec![(5..13, "host")]
        );

        assert_eq!(
            variable_ranges_in_str("Zürich {{city}}").collect::<Vec<_>>(),
            vec![(8..16, "city")]
        );
    }

    #[test]
    fn test_substitute_variables_in_str() {
        let variables = [
            ("host", "api.zaku.dev"),
            ("base_url", "https://{{host}}"),
            ("user_id", "1"),
            ("open_braces", "{{"),
            ("foo", "{{foo}}"),
            ("bar", "{{baz}}"),
            ("baz", "{{bar}}"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect::<HashMap<_, _>>();

        assert_eq!(
            substitute_variables_in_str("{{base_url}}/users/{{user_id}}", &variables),
            "https://api.zaku.dev/users/1"
        );
        assert_eq!(
            substitute_variables_in_str("{{base_url}}/hosts/{{host}}", &variables),
            "https://api.zaku.dev/hosts/api.zaku.dev"
        );

        assert_eq!(
            substitute_variables_in_str("{{foo}}", &variables),
            "{{foo}}"
        );
        assert_eq!(
            substitute_variables_in_str("{{bar}}", &variables),
            "{{bar}}"
        );
        assert_eq!(
            substitute_variables_in_str("Bearer {{token}}", &variables),
            "Bearer {{token}}"
        );
        assert_eq!(
            substitute_variables_in_str("{{ host }}", &variables),
            "{{ host }}"
        );

        assert_eq!(
            substitute_variables_in_str("https://{{host", &variables),
            "https://{{host"
        );
        assert_eq!(
            substitute_variables_in_str("{{host}/{{user_id}}", &variables),
            "{{host}/1"
        );
        assert_eq!(
            substitute_variables_in_str("{{}}/{{host}}", &variables),
            "{{}}/api.zaku.dev"
        );

        assert_eq!(
            substitute_variables_in_str("{{open_braces}}host}}", &variables),
            "{{host}}"
        );
    }
}
