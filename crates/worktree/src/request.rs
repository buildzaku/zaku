use serde::{Deserialize, Serialize};
use strum::EnumIter;

use path::RelPath;

use crate::SCHEMA_VERSION;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestFileState {
    Parsed(RequestFile),
    Invalid(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFile {
    pub meta: RequestFileMeta,
    pub http: RequestFileHttp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFileMeta {
    pub version: u32,
}

impl Default for RequestFileMeta {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFileHttp {
    pub method: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<RequestFileParam>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<RequestAuth>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<RequestFileHeader>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<RequestFileBody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<RequestSettings>,
}

impl Default for RequestFileHttp {
    fn default() -> Self {
        Self {
            method: "GET".to_string(),
            url: String::new(),
            params: Vec::new(),
            auth: None,
            headers: Vec::new(),
            body: None,
            settings: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFileParam {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "util::serde::is_false")]
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFileHeader {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "util::serde::is_false")]
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RequestFileBody {
    Text {
        #[serde(default)]
        data: String,
    },
    Json {
        #[serde(default)]
        data: String,
    },
    Html {
        #[serde(default)]
        data: String,
    },
    Xml {
        #[serde(default)]
        data: String,
    },
    #[serde(rename = "form-urlencoded")]
    FormUrlEncoded {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        data: Vec<RequestFileFormField>,
    },
}

impl RequestFileBody {
    pub fn body_type(&self) -> RequestFileBodyType {
        match self {
            Self::Text { .. } => RequestFileBodyType::Text,
            Self::Json { .. } => RequestFileBodyType::Json,
            Self::Html { .. } => RequestFileBodyType::Html,
            Self::Xml { .. } => RequestFileBodyType::Xml,
            Self::FormUrlEncoded { .. } => RequestFileBodyType::FormUrlEncoded,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFileFormField {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "util::serde::is_false")]
    pub disabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, EnumIter)]
#[serde(rename_all = "lowercase")]
pub enum RequestFileBodyType {
    Text,
    Json,
    Html,
    Xml,
    #[serde(rename = "form-urlencoded")]
    FormUrlEncoded,
}

impl RequestFileBodyType {
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Json => "JSON",
            Self::Html => "HTML",
            Self::Xml => "XML",
            Self::FormUrlEncoded => "URL Encoded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RequestAuth {
    None,
    Basic {
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
    },
    Bearer {
        #[serde(default)]
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
    },
}

impl RequestAuth {
    pub const DEFAULT_BEARER_PREFIX: &str = "Bearer";

    pub fn bearer(token: String, prefix: String) -> Self {
        Self::Bearer {
            token,
            prefix: (prefix != Self::DEFAULT_BEARER_PREFIX).then_some(prefix),
        }
    }

    pub fn auth_type(&self) -> RequestAuthType {
        match self {
            Self::None => RequestAuthType::None,
            Self::Basic { .. } => RequestAuthType::Basic,
            Self::Bearer { .. } => RequestAuthType::Bearer,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, EnumIter)]
#[serde(rename_all = "lowercase")]
pub enum RequestAuthType {
    None,
    Basic,
    Bearer,
}

impl RequestAuthType {
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Basic => "Basic Auth",
            Self::Bearer => "Bearer Token",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_cookies: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_cookies: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter)]
pub enum RequestSetting {
    SendCookies,
    StoreCookies,
}

impl RequestSetting {
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::SendCookies => "Automatically send cookies",
            Self::StoreCookies => "Automatically store cookies",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::SendCookies => {
                "Attach matching cookies from the cookie jar. Your own Cookie header is always sent."
            }
            Self::StoreCookies => {
                "Save cookies from Set-Cookie response headers into the cookie jar."
            }
        }
    }

    pub fn value(&self, settings: &RequestSettings) -> Option<bool> {
        match self {
            Self::SendCookies => settings.send_cookies,
            Self::StoreCookies => settings.store_cookies,
        }
    }

    pub fn set_value(&self, settings: &mut RequestSettings, value: Option<bool>) {
        match self {
            Self::SendCookies => settings.send_cookies = value,
            Self::StoreCookies => settings.store_cookies = value,
        }
    }
}

pub fn parse_request_file(contents: &str) -> RequestFileState {
    match toml::from_str::<RequestFile>(contents) {
        Ok(request_file) => RequestFileState::Parsed(request_file),
        Err(error) => RequestFileState::Invalid(error.to_string()),
    }
}

pub fn is_request_path(path: &RelPath) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"))
        && !path
            .components()
            .any(|component| component == path::project_config_folder_name())
}

pub fn request_method_short_name(method: &str) -> String {
    let method = method.trim().to_ascii_uppercase();
    match method.as_str() {
        "GET" => "GET".to_string(),
        "POST" => "POST".to_string(),
        "PUT" => "PUT".to_string(),
        "PATCH" => "PTCH".to_string(),
        "DELETE" => "DEL".to_string(),
        "HEAD" => "HEAD".to_string(),
        "OPTIONS" => "OPT".to_string(),
        "QUERY" => "QURY".to_string(),
        _ => method.chars().take(4).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use path::rel_path;

    #[test]
    fn test_parse_request_file() {
        let request_file = parse_request_file(indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "POST"
            url = "https://api.zaku.dev/search"
            params = [{ name = "query", value = "zaku" }, { name = "debug", value = "1", disabled = true }, { name = "test", value = "1" }]
            headers = [{ name = "Content-Type", value = "application/json" }, { name = "X-Debug", value = "1", disabled = true }]
            body = {
                type = "json",
                data = """
            {
              "query": "zaku"
            }"""
            }
        "#});

        assert_eq!(
            request_file,
            RequestFileState::Parsed(RequestFile {
                meta: RequestFileMeta {
                    version: SCHEMA_VERSION,
                },
                http: RequestFileHttp {
                    method: "POST".to_string(),
                    url: "https://api.zaku.dev/search".to_string(),
                    params: vec![
                        RequestFileParam {
                            name: "query".to_string(),
                            value: "zaku".to_string(),
                            disabled: false,
                        },
                        RequestFileParam {
                            name: "debug".to_string(),
                            value: "1".to_string(),
                            disabled: true,
                        },
                        RequestFileParam {
                            name: "test".to_string(),
                            value: "1".to_string(),
                            disabled: false,
                        },
                    ],
                    auth: None,
                    headers: vec![
                        RequestFileHeader {
                            name: "Content-Type".to_string(),
                            value: "application/json".to_string(),
                            disabled: false,
                        },
                        RequestFileHeader {
                            name: "X-Debug".to_string(),
                            value: "1".to_string(),
                            disabled: true,
                        },
                    ],
                    body: Some(RequestFileBody::Json {
                        data: indoc! {r#"
                            {
                              "query": "zaku"
                            }"#}
                        .to_string(),
                    }),
                    settings: None,
                },
            })
        );
    }

    #[gpui::test]
    async fn test_serialize_request_file() {
        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "POST".to_string(),
                url: "https://api.zaku.dev/search".to_string(),
                params: vec![
                    RequestFileParam {
                        name: "query".to_string(),
                        value: "zaku".to_string(),
                        disabled: false,
                    },
                    RequestFileParam {
                        name: "debug".to_string(),
                        value: "1".to_string(),
                        disabled: true,
                    },
                    RequestFileParam {
                        name: "test".to_string(),
                        value: "1".to_string(),
                        disabled: false,
                    },
                ],
                auth: None,
                headers: vec![
                    RequestFileHeader {
                        name: "Content-Type".to_string(),
                        value: "application/json".to_string(),
                        disabled: false,
                    },
                    RequestFileHeader {
                        name: "X-Debug".to_string(),
                        value: "1".to_string(),
                        disabled: true,
                    },
                ],
                body: Some(RequestFileBody::Json {
                    data: indoc! {r#"
                        {
                          "query": "zaku"
                        }"#}
                    .to_string(),
                }),
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "POST"
            url = "https://api.zaku.dev/search"
            params = [
              { name = "query", value = "zaku" },
              { name = "debug", value = "1", disabled = true },
              { name = "test", value = "1" }
            ]
            headers = [
              { name = "Content-Type", value = "application/json" },
              { name = "X-Debug", value = "1", disabled = true }
            ]
            body = {
              type = "json",
              data = """
            {
              "query": "zaku"
            }"""
            }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );
    }

    #[gpui::test]
    async fn test_form_url_encoded_round_trip() {
        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "POST".to_string(),
                url: "https://api.zaku.dev/form-urlencoded".to_string(),
                params: Vec::new(),
                auth: None,
                headers: Vec::new(),
                body: Some(RequestFileBody::FormUrlEncoded {
                    data: vec![
                        RequestFileFormField {
                            name: "foo".to_string(),
                            value: "bar".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "foo".to_string(),
                            value: " baz".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "bar".to_string(),
                            value: "qux".to_string(),
                            disabled: true,
                        },
                        RequestFileFormField {
                            name: " baz ".to_string(),
                            value: "\nthe quick brown fox\njumps over the lazy dog\n".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: String::new(),
                            value: "bar".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "baz".to_string(),
                            value: "\t ".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "é".to_string(),
                            value: "\t東京".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "qux".to_string(),
                            value: "+&=%20".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "qux".to_string(),
                            value: String::new(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "path".to_string(),
                            value: r"C:\a\b".to_string(),
                            disabled: false,
                        },
                    ],
                }),
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "POST"
            url = "https://api.zaku.dev/form-urlencoded"
            body = {
              type = "form-urlencoded",
              data = [
                { name = "foo", value = "bar" },
                { name = "foo", value = " baz" },
                { name = "bar", value = "qux", disabled = true },
                {
                  name = " baz ",
                  value = """

            the quick brown fox
            jumps over the lazy dog
            """
                },
                { name = "", value = "bar" },
                { name = "baz", value = "\t " },
                { name = "é", value = "\t東京" },
                { name = "qux", value = "+&=%20" },
                { name = "qux", value = "" },
                { name = "path", value = 'C:\a\b' }
              ]
            }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );

        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "POST".to_string(),
                url: "https://api.zaku.dev/form-urlencoded".to_string(),
                params: Vec::new(),
                auth: None,
                headers: Vec::new(),
                body: Some(RequestFileBody::FormUrlEncoded { data: Vec::new() }),
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "POST"
            url = "https://api.zaku.dev/form-urlencoded"
            body = { type = "form-urlencoded" }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );
    }

    #[gpui::test]
    async fn test_request_auth_round_trip() {
        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "GET".to_string(),
                url: "https://api.zaku.dev/users/1".to_string(),
                params: Vec::new(),
                auth: Some(RequestAuth::Basic {
                    username: "{{username}}".to_string(),
                    password: "{{password}}".to_string(),
                }),
                headers: Vec::new(),
                body: None,
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "GET"
            url = "https://api.zaku.dev/users/1"
            auth = { type = "basic", username = "{{username}}", password = "{{password}}" }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );

        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "GET".to_string(),
                url: "https://api.zaku.dev/users/1".to_string(),
                params: Vec::new(),
                auth: Some(RequestAuth::Bearer {
                    token: "{{token}}".to_string(),
                    prefix: None,
                }),
                headers: Vec::new(),
                body: None,
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "GET"
            url = "https://api.zaku.dev/users/1"
            auth = { type = "bearer", token = "{{token}}" }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );

        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "GET".to_string(),
                url: "https://api.zaku.dev/users/1".to_string(),
                params: Vec::new(),
                auth: Some(RequestAuth::Bearer {
                    token: "{{token}}".to_string(),
                    prefix: Some("Bot".to_string()),
                }),
                headers: Vec::new(),
                body: None,
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "GET"
            url = "https://api.zaku.dev/users/1"
            auth = { type = "bearer", token = "{{token}}", prefix = "Bot" }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );

        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "GET".to_string(),
                url: "https://api.zaku.dev/users/1".to_string(),
                params: Vec::new(),
                auth: Some(RequestAuth::Bearer {
                    token: "{{token}}".to_string(),
                    prefix: Some(String::new()),
                }),
                headers: Vec::new(),
                body: None,
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "GET"
            url = "https://api.zaku.dev/users/1"
            auth = { type = "bearer", token = "{{token}}", prefix = "" }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );

        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "GET".to_string(),
                url: "https://api.zaku.dev/users/1".to_string(),
                params: Vec::new(),
                auth: Some(RequestAuth::None),
                headers: Vec::new(),
                body: None,
                settings: None,
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "GET"
            url = "https://api.zaku.dev/users/1"
            auth = { type = "none" }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );
    }

    #[gpui::test]
    async fn test_request_settings_round_trip() {
        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "POST".to_string(),
                url: "https://api.zaku.dev/search".to_string(),
                params: Vec::new(),
                auth: None,
                headers: Vec::new(),
                body: Some(RequestFileBody::Json {
                    data: indoc! {r#"
                        {
                          "query": "zaku"
                        }"#}
                    .to_string(),
                }),
                settings: Some(RequestSettings {
                    send_cookies: Some(false),
                    store_cookies: Some(false),
                }),
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "POST"
            url = "https://api.zaku.dev/search"
            body = {
              type = "json",
              data = """
            {
              "query": "zaku"
            }"""
            }
            settings = { send_cookies = false, store_cookies = false }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );

        let request_file = RequestFile {
            meta: RequestFileMeta {
                version: SCHEMA_VERSION,
            },
            http: RequestFileHttp {
                method: "GET".to_string(),
                url: "https://api.zaku.dev/users/1".to_string(),
                params: Vec::new(),
                auth: None,
                headers: Vec::new(),
                body: None,
                settings: Some(RequestSettings {
                    send_cookies: None,
                    store_cookies: Some(true),
                }),
            },
        };

        let serialized = crate::to_pretty_toml(&request_file).await.unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "GET"
            url = "https://api.zaku.dev/users/1"
            settings = { store_cookies = true }
        "#};

        assert_eq!(serialized, expected);
        assert_eq!(
            parse_request_file(&serialized),
            RequestFileState::Parsed(request_file)
        );
    }

    #[test]
    fn test_is_request_path() {
        assert!(is_request_path(rel_path("req1.toml")));
        assert!(is_request_path(rel_path("foo/req2.toml")));
        assert!(is_request_path(rel_path("foo/req3.TOML")));

        assert!(!is_request_path(rel_path("README.md")));
        assert!(!is_request_path(rel_path(".gitignore")));
        assert!(!is_request_path(rel_path(".zaku/project.toml")));
        assert!(!is_request_path(rel_path(".zaku/environments/Dev.toml")));
        assert!(!is_request_path(rel_path("foo/.zaku/folder.toml")));
    }
}
