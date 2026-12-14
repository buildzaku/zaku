mod items;
mod persistence;

use anyhow::anyhow;
use base64::Engine as _;
use futures::{FutureExt, io::AsyncReadExt};
use gpui::{
    Anchor, AnyElement, App, Context, Div, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, ScrollHandle, SharedString, Subscription, Task, TextStyleRefinement, WeakEntity,
    Window, prelude::*,
};
use std::{
    iter,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use strum::IntoEnumIterator;

use actions::project_config_editor::{OpenSettingsAt, ProjectConfigEditorTab};
use editor::{Editor, EditorEvent, EditorMode, VariableProvider, VariableProviderDelegate};
use http_client::{
    AsyncBody, Builder, HttpClient, HttpRequestExt, Method, RedirectPolicy, StatusCode, Url, http,
};
use input::InputField;
use language::{Buffer, PLAIN_TEXT};
use multi_buffer::MultiBuffer;
use path::PathStyle;
use project::{
    Project, ProjectPath, RequestAuth, RequestAuthType, RequestBuffer, RequestBufferEvent,
    RequestFile, RequestFileBody, RequestFileBodyType, RequestFileFormField, RequestFileHeader,
    RequestFileHttp, RequestFileMeta, RequestFileParam, RequestFileState, RequestSetting,
    RequestSettings, Variable,
    project_config_store::{
        ProjectConfigStoreEvent, RequestScope, ResolvedRequestSettings, VariableScope,
    },
};
use response_panel::{
    Response, ResponseCookie, ResponseHeader, ResponsePanel, ResponsePanelTab, ResponseState,
    format_json,
};
use theme::{ActiveTheme, GlobalTheme};
use ui::{
    Button, ButtonCommon, ButtonSize, ButtonVariant, Checkbox, Clickable, Color, ContextMenu,
    DropdownMenu, DropdownVariant, DynamicSpacing, FixedWidth, Icon, IconAsset, IconButton,
    IconButtonShape, IconPosition, IconSize, Indicator, LineHeightStyle, Link, ScrollAxes,
    Scrollbars, StyledTypography, Text, TextCommon, TextSize, ToggleState, Tooltip, TrackLayout,
    WithScrollbar,
};
use workspace::{AppState, Workspace, WorkspaceEvent, pane::Pane};

const MAX_REDIRECTS: usize = 10;

pub fn init(cx: &mut App) {
    workspace::register_project_item::<RequestEditor>(cx);
    workspace::register_serializable_item::<RequestEditor>(cx);

    cx.observe_new(
        |workspace: &mut Workspace, window: Option<&mut Window>, cx: &mut Context<Workspace>| {
            if let Some(window) = window {
                let workspace_handle = cx.entity();

                cx.subscribe_in(
                    &workspace_handle,
                    window,
                    move |workspace, _, event, window, cx| match event {
                        WorkspaceEvent::ActiveItemChanged => {
                            update_response_panel(workspace, window, cx);
                        }
                        WorkspaceEvent::PaneAdded(_) | WorkspaceEvent::PaneRestored(_) => {}
                    },
                )
                .detach();
            }

            workspace.register_action(
                |workspace, _: &actions::workspace::SendRequest, window, cx| {
                    let pane = workspace.pane().clone();
                    window.defer(cx, move |window, cx| {
                        pane.update(cx, |pane, cx| {
                            pane.send_request(window, cx);
                        });
                    });
                },
            );
            workspace.register_action(|workspace, _: &actions::workspace::CancelRequest, _, cx| {
                if let Some(request_editor) = workspace.active_item_as::<RequestEditor>(cx) {
                    request_editor.update(cx, |request_editor, cx| {
                        request_editor.cancel_request(cx);
                    });
                }
            });
        },
    )
    .detach();
}

fn update_response_panel(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let active_request_editor = workspace.active_item_as::<RequestEditor>(cx);
    let (has_response_context, response, active_response_tab, on_active_response_tab_change) =
        if let Some(request_editor) = active_request_editor {
            let (has_response_context, response, active_response_tab) = {
                let request_editor = request_editor.read(cx);
                match &request_editor.request {
                    RequestEditorState::Ready(_) => (
                        true,
                        request_editor.response(),
                        request_editor.active_response_tab(),
                    ),
                    RequestEditorState::Invalid { .. } => (false, None, ResponsePanelTab::Body),
                }
            };
            (
                has_response_context,
                response,
                active_response_tab,
                has_response_context
                    .then(|| on_active_response_tab_change(request_editor.downgrade())),
            )
        } else {
            (false, None, ResponsePanelTab::Body, None)
        };

    let Some(response_panel) = workspace.panel::<ResponsePanel>(cx) else {
        return;
    };

    let should_open_response_panel = response_panel.update(cx, |response_panel, cx| {
        response_panel.set_response(
            response,
            active_response_tab,
            on_active_response_tab_change,
            has_response_context,
            cx,
        );

        if has_response_context {
            response_panel.take_auto_hidden()
        } else {
            false
        }
    });

    if has_response_context && should_open_response_panel {
        workspace.open_panel::<ResponsePanel>(window, cx);
        return;
    }

    if !has_response_context {
        let docks = [
            workspace.left_dock().clone(),
            workspace.bottom_dock().clone(),
        ];

        if let Some(open_dock) = docks.into_iter().find(|dock| {
            let dock = dock.read(cx);
            let Some(response_panel_index) = dock.panel_index_for_type::<ResponsePanel>() else {
                return false;
            };

            dock.is_open() && dock.active_panel_index() == Some(response_panel_index)
        }) {
            response_panel.update(cx, |response_panel, _| {
                response_panel.mark_auto_hidden();
            });

            open_dock.update(cx, |dock, cx| {
                dock.set_open(false, window, cx);
            });
        }
    }
}

fn on_active_response_tab_change(
    request_editor: WeakEntity<RequestEditor>,
) -> Rc<dyn Fn(ResponsePanelTab, &mut Context<ResponsePanel>)> {
    Rc::new(move |active_response_tab, cx| {
        if let Err(error) = request_editor.update(cx, |request_editor, cx| {
            request_editor.set_active_response_tab(active_response_tab, cx);
        }) {
            log::debug!("Failed to update active response tab: {error:?}");
        }
    })
}

fn response_headers(headers: &http::HeaderMap) -> Vec<ResponseHeader> {
    headers
        .iter()
        .map(|(name, value)| {
            ResponseHeader::new(
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

fn response_cookies(headers: &http::HeaderMap) -> Vec<ResponseCookie> {
    headers
        .get_all(http::header::SET_COOKIE)
        .iter()
        .filter_map(|header| {
            let header = String::from_utf8_lossy(header.as_bytes());
            let cookie = cookie::Cookie::parse(header.as_ref()).ok()?;
            Some(
                ResponseCookie::new(cookie.name().to_string(), cookie.value().to_string())
                    .domain(cookie.domain().map(str::to_string))
                    .path(cookie.path().map(str::to_string))
                    .expires(cookie.expires().map(|expires| {
                        expires.datetime().map_or_else(
                            || "session".to_string(),
                            |expires_datetime| expires_datetime.to_string(),
                        )
                    }))
                    .max_age(
                        cookie
                            .max_age()
                            .map(|max_age| max_age.whole_seconds().to_string()),
                    )
                    .secure(cookie.secure())
                    .http_only(cookie.http_only())
                    .same_site(cookie.same_site().map(|same_site| match same_site {
                        cookie::SameSite::Strict => "strict",
                        cookie::SameSite::Lax => "lax",
                        cookie::SameSite::None => "none",
                    })),
            )
        })
        .collect()
}

pub trait RequestPaneExt: Sized {
    fn send_request(&mut self, window: &mut Window, cx: &mut Context<Self>);
}

impl RequestPaneExt for Pane {
    fn send_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active_item) = self.active_item()
            && let Some(request_editor) = active_item.downcast::<RequestEditor>()
        {
            let item_id = active_item.item_id();
            self.unpreview_item_if_preview(item_id);
            cx.notify();
            request_editor.update(cx, |request_editor, cx| {
                request_editor.send_request(window, cx);
            });
        }
    }
}

fn normalize_url(url: &str) -> Option<Url> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }

    let url = if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else {
        format!("http://{url}")
    };

    Url::parse(&url).ok()
}

enum RequestEditorState {
    Ready(Request),
    Invalid {
        error: String,
        snapshot: Option<RequestSnapshot>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestEditorTab {
    Parameters,
    Authorization,
    Headers,
    Body,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestEditorEvent {
    RequestBufferEdited,
    DirtyChanged,
    Saved,
    TitleChanged,
    FileHandleChanged,
}

type RequestMeta = RequestFileMeta;

type RequestBodyType = RequestFileBodyType;

struct RequestHttp {
    method: Method,
    url: Entity<InputField>,
    params: Vec<KeyValueRow>,
    auth_type: Option<RequestAuthType>,
    basic_auth: BasicAuth,
    bearer_auth: BearerAuth,
    headers: Vec<KeyValueRow>,
    body_type: Option<RequestBodyType>,
    body: Option<RequestBody>,
    form_url_encoded: Vec<KeyValueRow>,
    settings: RequestSettings,
}

impl RequestHttp {
    fn url_editor(&self, cx: &App) -> Entity<Editor> {
        self.url
            .read(cx)
            .editor()
            .as_any()
            .downcast_ref::<Entity<Editor>>()
            .expect("url input should be backed by an editor")
            .clone()
    }

    fn auth(&self, cx: &App) -> Option<RequestAuth> {
        self.auth_type.map(|auth_type| match auth_type {
            RequestAuthType::None => RequestAuth::None,
            RequestAuthType::Basic => RequestAuth::Basic {
                username: self.basic_auth.username.read(cx).text(cx),
                password: self.basic_auth.password.read(cx).text(cx),
            },
            RequestAuthType::Bearer => RequestAuth::bearer(
                self.bearer_auth.token.read(cx).text(cx),
                self.bearer_auth.prefix.read(cx).text(cx),
            ),
        })
    }

    fn auth_editors(&self) -> [Entity<Editor>; 4] {
        [
            self.basic_auth.username.clone(),
            self.basic_auth.password.clone(),
            self.bearer_auth.token.clone(),
            self.bearer_auth.prefix.clone(),
        ]
    }
}

struct Request {
    meta: RequestMeta,
    http: RequestHttp,
}

impl Request {
    fn from_request_file(
        request_file: &RequestFile,
        variable_provider: &Rc<VariableProvider<RequestEditorVariableDelegate>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Self, String> {
        let method = Method::from_bytes(request_file.http.method.as_bytes()).map_err(|error| {
            format!(
                "Invalid request method `{}`: {error}",
                request_file.http.method
            )
        })?;
        let url = cx.new(|cx| InputField::new(window, cx, "https://example.com"));
        url.update(cx, |field, cx| {
            field.set_value(&request_file.http.url, window, cx);
        });
        let mut params = Vec::new();
        for param in &request_file.http.params {
            let mut row = self::new_kv_row(
                Some(&param.name),
                Some(&param.value),
                RequestKvKind::Param,
                variable_provider,
                window,
                cx,
            );
            row.set_disabled(param.disabled, cx);
            params.push(row);
        }
        let auth_type = request_file.http.auth.as_ref().map(RequestAuth::auth_type);
        let (username, password) = match &request_file.http.auth {
            Some(RequestAuth::Basic { username, password }) => {
                (username.as_str(), password.as_str())
            }
            Some(RequestAuth::None | RequestAuth::Bearer { .. }) | None => ("", ""),
        };
        let (token, prefix) = match &request_file.http.auth {
            Some(RequestAuth::Bearer { token, prefix }) => (
                token.as_str(),
                prefix
                    .as_deref()
                    .unwrap_or(RequestAuth::DEFAULT_BEARER_PREFIX),
            ),
            Some(RequestAuth::None | RequestAuth::Basic { .. }) | None => {
                ("", RequestAuth::DEFAULT_BEARER_PREFIX)
            }
        };
        let basic_auth = BasicAuth {
            username: self::new_input(
                EditorMode::SingleLine,
                None,
                Some(username),
                false,
                variable_provider,
                window,
                cx,
            ),
            password: self::new_input(
                EditorMode::SingleLine,
                None,
                Some(password),
                true,
                variable_provider,
                window,
                cx,
            ),
            password_masked: true,
        };
        let bearer_auth = BearerAuth {
            token: self::new_input(
                EditorMode::SingleLine,
                None,
                Some(token),
                true,
                variable_provider,
                window,
                cx,
            ),
            token_masked: true,
            prefix: self::new_input(
                EditorMode::SingleLine,
                None,
                Some(prefix),
                false,
                variable_provider,
                window,
                cx,
            ),
        };
        let mut headers = Vec::new();
        for header in &request_file.http.headers {
            let mut row = self::new_kv_row(
                Some(&header.name),
                Some(&header.value),
                RequestKvKind::Header,
                variable_provider,
                window,
                cx,
            );
            row.set_disabled(header.disabled, cx);
            headers.push(row);
        }
        let body_type = request_file
            .http
            .body
            .as_ref()
            .map(RequestFileBody::body_type);
        let mut body = None;
        let mut form_url_encoded = Vec::new();
        match &request_file.http.body {
            Some(
                RequestFileBody::Text { data }
                | RequestFileBody::Json { data }
                | RequestFileBody::Html { data }
                | RequestFileBody::Xml { data },
            ) => {
                body = Some(RequestBody::new(
                    data.clone(),
                    variable_provider,
                    window,
                    cx,
                ));
            }
            Some(RequestFileBody::FormUrlEncoded { data }) => {
                for field in data {
                    let mut row = self::new_kv_row(
                        Some(&field.name),
                        Some(&field.value),
                        RequestKvKind::FormUrlEncoded,
                        variable_provider,
                        window,
                        cx,
                    );
                    row.set_disabled(field.disabled, cx);
                    form_url_encoded.push(row);
                }
            }
            None => {}
        }

        let http = RequestHttp {
            method,
            url,
            params,
            auth_type,
            basic_auth,
            bearer_auth,
            headers,
            body_type,
            body,
            form_url_encoded,
            settings: request_file.http.settings.unwrap_or_default(),
        };
        http.url_editor(cx).update(cx, |editor, _| {
            editor.set_completion_provider(Some(variable_provider.clone()));
            editor.set_semantics_provider(Some(variable_provider.clone()));
        });

        Ok(Self {
            meta: request_file.meta.clone(),
            http,
        })
    }

    fn editors(&self, cx: &App) -> Vec<Entity<Editor>> {
        iter::once(self.http.url_editor(cx))
            .chain(
                self.http
                    .params
                    .iter()
                    .chain(&self.http.headers)
                    .chain(&self.http.form_url_encoded)
                    .flat_map(|row| [row.key.clone(), row.value.clone()]),
            )
            .chain(self.http.auth_editors())
            .chain(self.http.body.iter().map(RequestBody::editor))
            .collect()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct RequestSnapshot(RequestFile);

impl RequestSnapshot {
    fn from_request(request: &Request, cx: &App) -> Self {
        Self(RequestFile {
            meta: request.meta.clone(),
            http: RequestFileHttp {
                method: request.http.method.as_str().to_owned(),
                url: request.http.url.read(cx).value(cx),
                params: request
                    .http
                    .params
                    .iter()
                    .map(|param| RequestFileParam {
                        name: param.key.read(cx).text(cx),
                        value: param.value.read(cx).text(cx),
                        disabled: param.disabled,
                    })
                    .collect(),
                auth: request.http.auth(cx),
                headers: request
                    .http
                    .headers
                    .iter()
                    .map(|header| RequestFileHeader {
                        name: header.key.read(cx).text(cx),
                        value: header.value.read(cx).text(cx),
                        disabled: header.disabled,
                    })
                    .collect(),
                body: request.http.body_type.and_then(|body_type| {
                    let body = request.http.body.as_ref();
                    Some(match body_type {
                        RequestBodyType::Text => RequestFileBody::Text {
                            data: body?.data(cx),
                        },
                        RequestBodyType::Json => RequestFileBody::Json {
                            data: body?.data(cx),
                        },
                        RequestBodyType::Html => RequestFileBody::Html {
                            data: body?.data(cx),
                        },
                        RequestBodyType::Xml => RequestFileBody::Xml {
                            data: body?.data(cx),
                        },
                        RequestBodyType::FormUrlEncoded => RequestFileBody::FormUrlEncoded {
                            data: request
                                .http
                                .form_url_encoded
                                .iter()
                                .map(|row| RequestFileFormField {
                                    name: row.key.read(cx).text(cx),
                                    value: row.value.read(cx).text(cx),
                                    disabled: row.disabled,
                                })
                                .collect(),
                        },
                    })
                }),
                settings: (request.http.settings != RequestSettings::default())
                    .then_some(request.http.settings),
            },
        })
    }

    fn from_request_file(request_file: &RequestFile) -> Self {
        Self(request_file.clone())
    }
}

struct RequestBody {
    editor: Entity<Editor>,
    payload: Entity<MultiBuffer>,
}

impl RequestBody {
    fn new(
        data: impl Into<String>,
        variable_provider: &Rc<VariableProvider<RequestEditorVariableDelegate>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let data = data.into();
        let payload = cx.new(move |cx| {
            let buffer =
                cx.new(move |cx| Buffer::local(data, cx).with_language(PLAIN_TEXT.clone(), cx));
            MultiBuffer::singleton(buffer, cx)
        });
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_multibuffer(payload.clone(), window, cx);
            editor.set_completion_provider(Some(variable_provider.clone()));
            editor.set_semantics_provider(Some(variable_provider.clone()));
            editor
        });

        Self { editor, payload }
    }

    fn data(&self, cx: &App) -> String {
        self.payload.read(cx).snapshot(cx).text()
    }

    fn is_empty(&self, cx: &App) -> bool {
        self.payload.read(cx).snapshot(cx).is_empty()
    }

    fn editor(&self) -> Entity<Editor> {
        self.editor.clone()
    }
}

#[derive(Clone, Copy)]
enum RequestKvKind {
    Param,
    Header,
    FormUrlEncoded,
}

impl RequestKvKind {
    fn rows_mut(self, http: &mut RequestHttp) -> &mut Vec<KeyValueRow> {
        match self {
            RequestKvKind::Param => &mut http.params,
            RequestKvKind::Header => &mut http.headers,
            RequestKvKind::FormUrlEncoded => &mut http.form_url_encoded,
        }
    }

    fn id(self) -> &'static str {
        match self {
            RequestKvKind::Param => "parameters",
            RequestKvKind::Header => "headers",
            RequestKvKind::FormUrlEncoded => "form-urlencoded",
        }
    }

    fn row_id(self) -> &'static str {
        match self {
            RequestKvKind::Param => "param-row",
            RequestKvKind::Header => "header-row",
            RequestKvKind::FormUrlEncoded => "form-urlencoded-row",
        }
    }

    fn checkbox_id(self) -> &'static str {
        match self {
            RequestKvKind::Param => "param-checkbox",
            RequestKvKind::Header => "header-checkbox",
            RequestKvKind::FormUrlEncoded => "form-urlencoded-checkbox",
        }
    }

    fn remove_id(self) -> &'static str {
        match self {
            RequestKvKind::Param => "param-remove",
            RequestKvKind::Header => "header-remove",
            RequestKvKind::FormUrlEncoded => "form-urlencoded-remove",
        }
    }

    fn add_id(self) -> &'static str {
        match self {
            RequestKvKind::Param => "param-add",
            RequestKvKind::Header => "header-add",
            RequestKvKind::FormUrlEncoded => "form-urlencoded-add",
        }
    }

    fn add_label(self) -> &'static str {
        match self {
            RequestKvKind::Param => "Add Parameter",
            RequestKvKind::Header => "Add Header",
            RequestKvKind::FormUrlEncoded => "Add Field",
        }
    }

    fn scrollbar_id(self) -> &'static str {
        match self {
            RequestKvKind::Param => "parameters-scrollbar",
            RequestKvKind::Header => "headers-scrollbar",
            RequestKvKind::FormUrlEncoded => "form-urlencoded-scrollbar",
        }
    }
}

struct BasicAuth {
    username: Entity<Editor>,
    password: Entity<Editor>,
    password_masked: bool,
}

struct BearerAuth {
    token: Entity<Editor>,
    token_masked: bool,
    prefix: Entity<Editor>,
}

fn new_input(
    mode: EditorMode,
    placeholder: Option<&str>,
    text: Option<&str>,
    masked: bool,
    variable_provider: &Rc<VariableProvider<RequestEditorVariableDelegate>>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Editor> {
    cx.new(|cx| {
        let buffer = Editor::empty_buffer(cx);
        let mut editor = Editor::new(mode, buffer, window, cx);
        if let Some(placeholder) = placeholder {
            editor.set_placeholder_text(placeholder, cx);
        }
        editor.set_masked(masked, cx);
        editor.set_completion_provider(Some(variable_provider.clone()));
        editor.set_semantics_provider(Some(variable_provider.clone()));
        if let Some(text) = text {
            editor.set_text(text, window, cx);
        }
        editor
    })
}

struct KeyValueRow {
    key: Entity<Editor>,
    value: Entity<Editor>,
    disabled: bool,
}

impl KeyValueRow {
    fn is_empty(&self, cx: &App) -> bool {
        self.key.read(cx).text(cx).trim().is_empty()
            && self.value.read(cx).text(cx).trim().is_empty()
    }

    fn set_disabled(&mut self, disabled: bool, cx: &mut App) {
        self.disabled = disabled;
        for editor in [&self.key, &self.value] {
            editor.update(cx, |editor, cx| {
                editor.set_muted(disabled);
                cx.notify();
            });
        }
    }
}

fn new_kv_row(
    key: Option<&str>,
    value: Option<&str>,
    kind: RequestKvKind,
    variable_provider: &Rc<VariableProvider<RequestEditorVariableDelegate>>,
    window: &mut Window,
    cx: &mut App,
) -> KeyValueRow {
    let key = self::new_input(
        EditorMode::SingleLine,
        Some("Key"),
        key,
        false,
        variable_provider,
        window,
        cx,
    );
    let editor_mode = match kind {
        RequestKvKind::Param | RequestKvKind::FormUrlEncoded => EditorMode::AutoHeight {
            min_lines: 1,
            max_lines: Some(4),
        },
        RequestKvKind::Header => EditorMode::SingleLine,
    };
    let value = self::new_input(
        editor_mode,
        Some("Value"),
        value,
        false,
        variable_provider,
        window,
        cx,
    );
    KeyValueRow {
        key,
        value,
        disabled: false,
    }
}

fn input_box(editor: &Entity<Editor>, disabled: bool, cx: &mut App) -> Div {
    let text_style = TextStyleRefinement {
        color: Some(cx.theme().colors().text),
        line_height: Some(gpui::relative(1.2)),
        ..Default::default()
    };
    editor.update(cx, |editor, _| {
        editor.set_text_style_refinement(text_style);
    });

    let theme_colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    gpui::div()
        .flex()
        .flex_1()
        .min_w_0()
        .min_h_8()
        .px_2()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(if disabled {
            theme_colors.border_disabled
        } else {
            theme_colors.border_variant
        })
        .bg(theme_colors.editor_background)
        .track_focus(&focus_handle)
        .focus(|this| {
            this.border_color(if disabled {
                theme_colors.border_disabled
            } else {
                theme_colors.border_focused
            })
        })
        .child(editor.clone())
}

fn scoped_variables(
    project: &Entity<Project>,
    buffer: &Entity<RequestBuffer>,
    cx: &App,
) -> Option<Vec<(VariableScope, Variable)>> {
    let project_config_store = project.read(cx).project_config_store().read(cx);
    // Config files are still loading, so color nothing and show no completions.
    if !project_config_store.initial_load_completed() {
        return None;
    }

    Some(
        project::ProjectItem::project_path(buffer.read(cx), cx).map_or_default(|request_path| {
            project_config_store
                .scoped_variables_for_request(&request_path)
                .into_iter()
                .map(|(scope, variable)| (scope, variable.clone()))
                .collect()
        }),
    )
}

struct RequestEditorVariableDelegate {
    project: Entity<Project>,
    buffer: Entity<RequestBuffer>,
}

impl VariableProviderDelegate for RequestEditorVariableDelegate {
    fn variables(&self, cx: &App) -> Option<Vec<(VariableScope, Variable)>> {
        self::scoped_variables(&self.project, &self.buffer, cx)
    }
}

pub struct RequestEditor {
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    buffer: Entity<RequestBuffer>,
    variable_provider: Rc<VariableProvider<RequestEditorVariableDelegate>>,
    request: RequestEditorState,
    request_snapshot: Option<RequestSnapshot>,
    active_tab: RequestEditorTab,
    active_response_tab: ResponsePanelTab,
    response: Option<Entity<Response>>,
    request_task: Task<()>,
    http_client: Arc<dyn HttpClient>,
    params_scroll_handle: ScrollHandle,
    auth_scroll_handle: ScrollHandle,
    headers_scroll_handle: ScrollHandle,
    form_url_encoded_scroll_handle: ScrollHandle,
    settings_scroll_handle: ScrollHandle,
    input_subscriptions: Vec<Subscription>,
    body_subscription: Option<Subscription>,
    response_subscription: Option<Subscription>,
    _buffer_subscription: Subscription,
    _project_config_store_subscription: Subscription,
    _theme_subscription: Subscription,
}

impl RequestEditor {
    fn for_buffer(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        buffer: Entity<RequestBuffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let variable_provider = Rc::new(VariableProvider::new(RequestEditorVariableDelegate {
            project: project.clone(),
            buffer: buffer.clone(),
        }));
        let request_file = buffer.read(cx).request_file().clone();
        let (request, request_snapshot, input_subscriptions, body_subscription) =
            Self::state_from_request_file(request_file, &variable_provider, window, cx);
        let request_editor = cx.weak_entity();
        let buffer_subscription = window.subscribe(
            &buffer,
            cx,
            move |buffer, event: &RequestBufferEvent, window, cx| match event {
                RequestBufferEvent::DirtyChanged => {
                    if let Err(error) = request_editor.update(cx, |_, cx| {
                        cx.emit(RequestEditorEvent::DirtyChanged);
                        cx.notify();
                    }) {
                        log::debug!("Failed to update request editor tab: {error:?}");
                    }
                }
                RequestBufferEvent::FileHandleChanged => {
                    if let Err(error) = request_editor.update(cx, |request_editor, cx| {
                        request_editor.update_variable_highlights(cx);
                        cx.emit(RequestEditorEvent::TitleChanged);
                        cx.emit(RequestEditorEvent::FileHandleChanged);
                        cx.notify();
                    }) {
                        log::debug!("Failed to update request editor tab: {error:?}");
                    }
                }
                RequestBufferEvent::Saved => {
                    if let Err(error) = request_editor.update(cx, |_, cx| {
                        cx.emit(RequestEditorEvent::Saved);
                        cx.notify();
                    }) {
                        log::debug!("Failed to update request editor tab: {error:?}");
                    }
                }
                RequestBufferEvent::Reloaded => {
                    let request_file = buffer.read(cx).request_file().clone();
                    if let Err(error) = request_editor.update(cx, |request_editor, cx| {
                        let (request, request_snapshot, input_subscriptions, body_subscription) =
                            Self::state_from_request_file(
                                request_file,
                                &request_editor.variable_provider,
                                window,
                                cx,
                            );
                        request_editor.request = request;
                        request_editor.request_snapshot = request_snapshot;
                        request_editor.input_subscriptions = input_subscriptions;
                        request_editor.body_subscription = body_subscription;
                        request_editor.set_language_for_body(cx);
                        request_editor.update_variable_highlights(cx);
                        cx.emit(RequestEditorEvent::TitleChanged);
                        cx.notify();
                    }) {
                        log::debug!("Failed to reload request editor: {error:?}");
                    }
                }
                RequestBufferEvent::ReloadNeeded => {}
            },
        );
        let project_config_store = project.read(cx).project_config_store().clone();
        let project_config_store_subscription = cx.subscribe(
            &project_config_store,
            |request_editor, _, event: &ProjectConfigStoreEvent, cx| match event {
                ProjectConfigStoreEvent::ConfigFileUpdated(_)
                | ProjectConfigStoreEvent::ConfigFilesLoaded
                | ProjectConfigStoreEvent::ActiveEnvironmentChanged => {
                    request_editor.update_variable_highlights(cx);
                    cx.notify();
                }
            },
        );
        let theme_subscription =
            cx.observe_global_in::<GlobalTheme>(window, |request_editor, _, cx| {
                request_editor.update_variable_highlights(cx);
            });

        let this = Self {
            focus_handle,
            workspace,
            project,
            buffer,
            variable_provider,
            request,
            request_snapshot,
            active_tab: RequestEditorTab::Parameters,
            active_response_tab: ResponsePanelTab::Body,
            response: None,
            request_task: Task::ready(()),
            http_client: AppState::global(cx).client.http_client(),
            params_scroll_handle: ScrollHandle::new(),
            auth_scroll_handle: ScrollHandle::new(),
            headers_scroll_handle: ScrollHandle::new(),
            form_url_encoded_scroll_handle: ScrollHandle::new(),
            settings_scroll_handle: ScrollHandle::new(),
            input_subscriptions,
            body_subscription,
            response_subscription: None,
            _buffer_subscription: buffer_subscription,
            _project_config_store_subscription: project_config_store_subscription,
            _theme_subscription: theme_subscription,
        };
        this.set_language_for_body(cx);
        this.update_variable_highlights(cx);
        this
    }

    fn project_path(&self, cx: &App) -> Option<ProjectPath> {
        project::ProjectItem::project_path(self.buffer.read(cx), cx)
    }

    fn path_style(&self, cx: &App) -> PathStyle {
        self.project.read(cx).path_style(cx)
    }

    fn inherited_request_settings(&self, cx: &App) -> ResolvedRequestSettings {
        self.project_path(cx).map_or_default(|request_path| {
            self.project
                .read(cx)
                .project_config_store()
                .read(cx)
                .inherited_settings_for_path(&request_path)
        })
    }

    fn response(&self) -> Option<Entity<Response>> {
        self.response.clone()
    }

    fn active_response_tab(&self) -> ResponsePanelTab {
        self.active_response_tab
    }

    fn set_active_response_tab(
        &mut self,
        active_response_tab: ResponsePanelTab,
        cx: &mut Context<Self>,
    ) {
        if self.active_response_tab != active_response_tab {
            self.active_response_tab = active_response_tab;
            cx.notify();
        }
    }

    fn unpreview_tab(&self, cx: &mut Context<Self>) {
        let request_editor_id = cx.entity().entity_id();
        if let Err(error) = self.workspace.update(cx, |workspace, cx| {
            workspace.pane().update(cx, |pane, cx| {
                pane.unpreview_item_if_preview(request_editor_id);
                cx.notify();
            });
        }) {
            log::debug!("Failed to unpreview request editor: {error:?}");
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        self.project_path(cx)
            .and_then(|project_path| {
                project_path.path.file_name().map(|file_name| {
                    let file_name = file_name.strip_suffix(".toml").unwrap_or(file_name);
                    SharedString::from(file_name.to_owned())
                })
            })
            .unwrap_or_else(|| SharedString::from("HTTP Request"))
    }

    fn path_for_request(
        &self,
        height: usize,
        include_file_name: bool,
        cx: &App,
    ) -> Option<SharedString> {
        let project_path = self.project_path(cx)?;
        let path_style = self.path_style(cx);
        let height = height.saturating_add(1);
        let mut components = project_path
            .path
            .components()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();

        if components.is_empty() {
            return None;
        }

        let start = components.len().saturating_sub(height);
        let mut components = components.split_off(start);

        if include_file_name {
            if let Some(file_name) = components.last_mut() {
                *file_name = self.title(cx).to_string();
            }
        } else {
            components.pop()?;
        }

        if components.is_empty() {
            return None;
        }

        Some(SharedString::from(
            components.join(path_style.primary_separator()),
        ))
    }

    fn subscribe_to_request(
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        let mut subscriptions = Vec::new();
        subscriptions.push(Self::subscribe_to_editor(
            &request.http.url_editor(cx),
            window,
            cx,
        ));
        for row in request
            .http
            .params
            .iter()
            .chain(&request.http.headers)
            .chain(&request.http.form_url_encoded)
        {
            subscriptions.push(Self::subscribe_to_editor(&row.key, window, cx));
            subscriptions.push(Self::subscribe_to_editor(&row.value, window, cx));
        }
        for editor in request.http.auth_editors() {
            subscriptions.push(Self::subscribe_to_editor(&editor, window, cx));
        }
        subscriptions
    }

    fn subscribe_to_editor(
        editor: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let request_editor = cx.weak_entity();
        window.subscribe(editor, cx, move |editor, event: &EditorEvent, _, cx| {
            if *event == EditorEvent::BufferEdited
                && let Err(error) = request_editor.update(cx, |request_editor, cx| {
                    request_editor.mark_edited(cx);
                    let variables =
                        self::scoped_variables(&request_editor.project, &request_editor.buffer, cx);
                    editor.update(cx, |editor, cx| {
                        editor.highlight_variables(variables.as_deref(), cx);
                    });
                })
            {
                log::debug!("Failed to update request editor edit state: {error:?}");
            }
        })
    }

    fn update_variable_highlights(&self, cx: &mut Context<Self>) {
        let RequestEditorState::Ready(request) = &self.request else {
            return;
        };

        let variables = self::scoped_variables(&self.project, &self.buffer, cx);
        for editor in request.editors(cx) {
            editor.update(cx, |editor, cx| {
                editor.highlight_variables(variables.as_deref(), cx);
            });
        }
    }

    fn set_language_for_body(&self, cx: &mut Context<Self>) {
        let Some((body_type, payload)) = (match &self.request {
            RequestEditorState::Ready(request) => request
                .http
                .body
                .as_ref()
                .map(|body| (request.http.body_type, body.payload.clone())),
            RequestEditorState::Invalid { .. } => None,
        }) else {
            return;
        };

        let language_name = match body_type {
            Some(RequestBodyType::Text) | None => {
                payload.update(cx, |payload, cx| {
                    if let Some(buffer) = payload.as_singleton() {
                        buffer.update(cx, |buffer, cx| {
                            buffer.set_language(Some(PLAIN_TEXT.clone()), cx);
                        });
                    }
                });
                return;
            }
            Some(RequestBodyType::Json) => "JSON",
            Some(RequestBodyType::Html) => "HTML",
            Some(RequestBodyType::Xml) => "XML",
            Some(RequestBodyType::FormUrlEncoded) => return,
        };

        let payload_id = payload.entity_id();
        let languages = AppState::global(cx).languages.clone();
        cx.spawn(async move |this, cx| {
            let language = match languages.language_for_name(language_name).await {
                Ok(language) => language,
                Err(error) => {
                    log::error!("Failed to load {language_name} language: {error:?}");
                    PLAIN_TEXT.clone()
                }
            };

            if let Err(error) = this.update(cx, |request_editor, cx| {
                let RequestEditorState::Ready(request) = &request_editor.request else {
                    return;
                };
                if request.http.body_type != body_type {
                    return;
                }
                let Some(body) = request.http.body.as_ref() else {
                    return;
                };
                if body.payload.entity_id() != payload_id {
                    return;
                }

                body.payload.update(cx, |payload, cx| {
                    if let Some(buffer) = payload.as_singleton() {
                        let language = language.clone();
                        buffer.update(cx, |buffer, cx| {
                            buffer.set_language(Some(language), cx);
                        });
                    }
                });
            }) {
                log::debug!("Failed to set request body language: {error:?}");
            }
        })
        .detach();
    }

    fn state_from_request_file(
        request_file: RequestFileState,
        variable_provider: &Rc<VariableProvider<RequestEditorVariableDelegate>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        RequestEditorState,
        Option<RequestSnapshot>,
        Vec<Subscription>,
        Option<Subscription>,
    ) {
        let request = match request_file {
            RequestFileState::Parsed(request_file) => {
                match Request::from_request_file(&request_file, variable_provider, window, cx) {
                    Ok(request) => RequestEditorState::Ready(request),
                    Err(error) => RequestEditorState::Invalid {
                        error,
                        snapshot: Some(RequestSnapshot::from_request_file(&request_file)),
                    },
                }
            }
            RequestFileState::Invalid(error) => RequestEditorState::Invalid {
                error,
                snapshot: None,
            },
        };
        let request_snapshot = match &request {
            RequestEditorState::Ready(request) => Some(RequestSnapshot::from_request(request, cx)),
            RequestEditorState::Invalid { snapshot, .. } => snapshot.clone(),
        };
        let input_subscriptions = match &request {
            RequestEditorState::Ready(request) => Self::subscribe_to_request(request, window, cx),
            RequestEditorState::Invalid { .. } => Vec::new(),
        };
        let body_subscription = match &request {
            RequestEditorState::Ready(request) => request
                .http
                .body
                .as_ref()
                .map(|body| Self::subscribe_to_editor(&body.editor, window, cx)),
            RequestEditorState::Invalid { .. } => None,
        };

        (
            request,
            request_snapshot,
            input_subscriptions,
            body_subscription,
        )
    }

    fn mark_edited(&mut self, cx: &mut Context<Self>) {
        let request_snapshot = match &self.request {
            RequestEditorState::Ready(request) => Some(RequestSnapshot::from_request(request, cx)),
            RequestEditorState::Invalid { .. } => None,
        };
        let is_dirty = if let (Some(saved_snapshot), Some(snapshot)) =
            (self.request_snapshot.as_ref(), request_snapshot.as_ref())
        {
            snapshot != saved_snapshot
        } else {
            false
        };
        let request = request_snapshot
            .as_ref()
            .map(|snapshot| RequestFileState::Parsed(snapshot.0.clone()));
        let dirty_changed = self.buffer.update(cx, |buffer, cx| {
            if let Some(request) = request {
                buffer.set_request_file(request, cx);
            }
            buffer.set_dirty(is_dirty, cx)
        });

        cx.emit(RequestEditorEvent::RequestBufferEdited);
        if dirty_changed {
            cx.emit(RequestEditorEvent::DirtyChanged);
        }
        cx.notify();
    }

    fn toggle_auth_masked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let RequestEditorState::Ready(request) = &mut self.request else {
            return;
        };
        let (editor, masked) = match request.http.auth_type {
            Some(RequestAuthType::Basic) => (
                &request.http.basic_auth.password,
                &mut request.http.basic_auth.password_masked,
            ),
            Some(RequestAuthType::Bearer) => (
                &request.http.bearer_auth.token,
                &mut request.http.bearer_auth.token_masked,
            ),
            Some(RequestAuthType::None) | None => return,
        };
        *masked = !*masked;
        let masked = *masked;
        editor.update(cx, |editor, cx| editor.set_masked(masked, cx));
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn set_auth_type(&mut self, auth_type: Option<RequestAuthType>, cx: &mut Context<Self>) {
        if let RequestEditorState::Ready(request) = &mut self.request
            && request.http.auth_type != auth_type
        {
            request.http.auth_type = auth_type;
            self.mark_edited(cx);
        }
    }

    fn set_request_setting(
        &mut self,
        setting: RequestSetting,
        value: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if let RequestEditorState::Ready(request) = &mut self.request
            && setting.value(&request.http.settings) != value
        {
            setting.set_value(&mut request.http.settings, value);
            self.mark_edited(cx);
        }
    }

    fn set_body_type(
        &mut self,
        body_type: Option<RequestBodyType>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut edited = false;
        let mut should_set_language_for_body = false;

        if let RequestEditorState::Ready(request) = &mut self.request {
            match body_type {
                Some(
                    RequestBodyType::Text
                    | RequestBodyType::Json
                    | RequestBodyType::Html
                    | RequestBodyType::Xml,
                ) => {
                    if request.http.body.is_none() {
                        let body = RequestBody::new("", &self.variable_provider, window, cx);
                        self.body_subscription =
                            Some(Self::subscribe_to_editor(&body.editor, window, cx));
                        request.http.body = Some(body);
                        should_set_language_for_body = true;
                    }

                    if request.http.body_type != body_type {
                        request.http.body_type = body_type;
                        should_set_language_for_body = true;
                        edited = true;
                    }
                }
                Some(RequestBodyType::FormUrlEncoded) => {
                    if request.http.body_type != Some(RequestBodyType::FormUrlEncoded) {
                        request.http.body_type = Some(RequestBodyType::FormUrlEncoded);
                        edited = true;
                    }
                }
                None => {
                    if request.http.body_type.take().is_some() {
                        should_set_language_for_body = true;
                        edited = true;
                    }
                }
            }
        }

        if should_set_language_for_body {
            self.set_language_for_body(cx);
        }

        if edited {
            self.mark_edited(cx);
        }
    }

    fn is_fetching(&self, cx: &App) -> bool {
        self.response.as_ref().is_some_and(|response| {
            matches!(response.read(cx).state(), ResponseState::Fetching { .. })
        })
    }

    fn cancel_request(&mut self, cx: &mut Context<Self>) {
        if !self.is_fetching(cx) {
            return;
        }

        self.request_task = Task::ready(());
        if let Some(response) = &self.response {
            response.update(cx, |response, cx| response.cancel_response(cx));
        }
        cx.notify();
    }

    pub fn send_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_fetching(cx) {
            return;
        }

        let RequestEditorState::Ready(request) = &self.request else {
            return;
        };

        let variables = self.project_path(cx).map_or_default(|request_path| {
            self.project
                .read(cx)
                .project_config_store()
                .read(cx)
                .variables_for_request(&request_path)
        });
        let request_method = request.http.method.clone();
        let request_url =
            project::substitute_variables_in_str(&request.http.url.read(cx).value(cx), &variables);
        let request_params = request
            .http
            .params
            .iter()
            .filter_map(|param| {
                if param.disabled {
                    return None;
                }

                let name =
                    project::substitute_variables_in_str(&param.key.read(cx).text(cx), &variables)
                        .trim()
                        .to_string();
                if name.is_empty() {
                    return None;
                }

                let value = project::substitute_variables_in_str(
                    &param.value.read(cx).text(cx),
                    &variables,
                );
                Some((name, value))
            })
            .collect::<Vec<_>>();
        let request_auth = match request.http.auth_type {
            Some(_) => request.http.auth(cx),
            None => self.project_path(cx).and_then(|request_path| {
                self.project
                    .read(cx)
                    .project_config_store()
                    .read(cx)
                    .inherited_auth_for_path(&request_path)
                    .map(|(_, auth)| auth.clone())
            }),
        };
        let inherited_settings = self.inherited_request_settings(cx);
        let send_cookies = request
            .http
            .settings
            .send_cookies
            .unwrap_or(inherited_settings.send_cookies.value);
        let store_cookies = request
            .http
            .settings
            .store_cookies
            .unwrap_or(inherited_settings.store_cookies.value);
        let authorization = match request_auth {
            Some(RequestAuth::Basic { username, password }) => {
                let username = project::substitute_variables_in_str(&username, &variables);
                let password = project::substitute_variables_in_str(&password, &variables);
                let credentials = base64::engine::general_purpose::STANDARD
                    .encode(format!("{username}:{password}"));
                Some(format!("Basic {credentials}"))
            }
            Some(RequestAuth::Bearer { token, prefix }) => {
                let token = project::substitute_variables_in_str(&token, &variables)
                    .trim()
                    .to_string();
                let prefix = project::substitute_variables_in_str(
                    prefix
                        .as_deref()
                        .unwrap_or(RequestAuth::DEFAULT_BEARER_PREFIX),
                    &variables,
                )
                .trim()
                .to_string();
                Some(format!("{prefix} {token}").trim().to_string())
            }
            Some(RequestAuth::None) | None => None,
        };
        let mut request_headers = Vec::new();
        let mut content_type = None;
        for header in &request.http.headers {
            if header.disabled {
                continue;
            }

            let name =
                project::substitute_variables_in_str(&header.key.read(cx).text(cx), &variables)
                    .trim()
                    .to_string();
            if name.is_empty()
                || (authorization.is_some() && name.eq_ignore_ascii_case("authorization"))
            {
                continue;
            }

            let value =
                project::substitute_variables_in_str(&header.value.read(cx).text(cx), &variables);
            if name.eq_ignore_ascii_case("content-type") {
                content_type = Some((name, value));
            } else {
                request_headers.push((name, value));
            }
        }
        if let Some(authorization) = authorization {
            request_headers.push(("Authorization".to_string(), authorization));
        }
        let request_body = match request.http.body_type {
            Some(
                RequestBodyType::Text
                | RequestBodyType::Json
                | RequestBodyType::Html
                | RequestBodyType::Xml,
            ) => request
                .http
                .body
                .as_ref()
                .map(|body| project::substitute_variables_in_str(&body.data(cx), &variables))
                .filter(|body| !body.is_empty()),
            Some(RequestBodyType::FormUrlEncoded) => {
                content_type.get_or_insert_with(|| {
                    (
                        "Content-Type".to_string(),
                        "application/x-www-form-urlencoded".to_string(),
                    )
                });
                let fields = request
                    .http
                    .form_url_encoded
                    .iter()
                    .filter(|row| !row.disabled)
                    .map(|row| {
                        (
                            project::substitute_variables_in_str(
                                &row.key.read(cx).text(cx),
                                &variables,
                            ),
                            project::substitute_variables_in_str(
                                &row.value.read(cx).text(cx),
                                &variables,
                            ),
                        )
                    });

                Some(
                    url::form_urlencoded::Serializer::new(String::new())
                        .extend_pairs(fields)
                        .finish(),
                )
            }
            None => None,
        };
        if let Some(content_type) = content_type {
            request_headers.push(content_type);
        }

        let Ok(Some(response_panel)) = self.workspace.update(cx, |workspace, cx| {
            workspace.open_panel::<ResponsePanel>(window, cx);
            workspace.panel::<ResponsePanel>(cx)
        }) else {
            return;
        };
        let response = self
            .response
            .get_or_insert_with(|| {
                let response = cx.new(|cx| Response::new(window, cx));
                self.response_subscription = Some(cx.observe(&response, |_, _, cx| {
                    cx.notify();
                }));
                response
            })
            .clone();
        let active_response_tab = self.active_response_tab;
        let on_active_response_tab_change = on_active_response_tab_change(cx.weak_entity());
        response_panel.update(cx, |panel, cx| {
            panel.set_response(
                Some(response.clone()),
                active_response_tab,
                Some(on_active_response_tab_change),
                true,
                cx,
            );
        });

        let request_id = response.update(cx, |response, cx| response.begin_response(window, cx));
        response.update(cx, |response, cx| {
            response.set_state(
                request_id,
                ResponseState::Fetching {
                    bytes_received: 0,
                    elapsed_duration: Duration::default(),
                },
                cx,
            );
        });

        telemetry::event!("Request Sent", method = request_method.as_str());

        let request_started_at = Instant::now();
        let http_client = self.http_client.clone();
        let cookie_store = self.project.read(cx).cookie_store().clone();
        let languages = AppState::global(cx).languages.clone();

        self.request_task = window.spawn(cx, async move |cx| {
            let Some(mut request_url) = normalize_url(&request_url) else {
                response.update(cx, |response, cx| {
                    response.set_state(
                        request_id,
                        ResponseState::Error {
                            bytes_received: 0,
                            elapsed_duration: request_started_at.elapsed(),
                        },
                        cx,
                    );
                    response.set_payload(
                        request_id,
                        "Error: invalid URL".to_owned(),
                        None,
                        None,
                        cx,
                    );
                });
                return;
            };

            if !request_params.is_empty() {
                let mut query_pairs = request_url.query_pairs_mut();
                for (name, value) in request_params {
                    query_pairs.append_pair(&name, &value);
                }
            }

            let progress_timer = cx
                .background_executor()
                .timer(Duration::from_millis(50))
                .fuse();
            futures::pin_mut!(progress_timer);

            let mut request_method = request_method;
            let mut request_headers = request_headers;
            let mut request_body = request_body;
            let mut redirect_count = 0;
            let send_result: anyhow::Result<http::Response<AsyncBody>> = loop {
                let mut headers = request_headers.clone();
                let request_cookies = if send_cookies {
                    cookie_store.read_with(cx, |cookie_store, _| {
                        let request_cookie_names = headers
                            .iter()
                            .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                            .flat_map(|(_, value)| value.split(';'))
                            .filter_map(|cookie| Some(cookie.split_once('=')?.0.trim()))
                            .collect::<Vec<_>>();
                        cookie_store
                            .request_cookies(&request_url)
                            .filter(|(name, _)| !request_cookie_names.contains(name))
                            .map(|(name, value)| format!("{name}={value}"))
                            .collect::<Vec<_>>()
                    })
                } else {
                    Vec::new()
                };
                if !request_cookies.is_empty() {
                    let request_cookies = request_cookies.join("; ");
                    match headers
                        .iter_mut()
                        .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                    {
                        Some((_, value)) => {
                            let existing_cookies = value.trim_end_matches([';', ' ']);
                            *value = if existing_cookies.is_empty() {
                                request_cookies
                            } else {
                                format!("{existing_cookies}; {request_cookies}")
                            };
                        }
                        None => headers.push(("Cookie".to_string(), request_cookies)),
                    }
                }

                let mut builder = Builder::new()
                    .method(request_method.clone())
                    .uri(request_url.as_str())
                    .follow_redirects(RedirectPolicy::NoFollow);
                for (name, value) in &headers {
                    builder = builder.header(name.as_str(), value.as_str());
                }

                let request = match builder.body(
                    request_body
                        .clone()
                        .map_or_else(AsyncBody::empty, AsyncBody::from),
                ) {
                    Ok(request) => request,
                    Err(error) => break Err(error.into()),
                };

                let send_request = http_client.send(request).fuse();
                futures::pin_mut!(send_request);

                let received = loop {
                    futures::select_biased! {
                        send_result = send_request => break send_result,
                        () = progress_timer => {
                            let still_active = response.update(cx, |response, cx| {
                                response.set_state(
                                    request_id,
                                    ResponseState::Fetching {
                                        bytes_received: 0,
                                        elapsed_duration: request_started_at.elapsed(),
                                    },
                                    cx,
                                )
                            });
                            if !still_active {
                                return;
                            }

                            progress_timer.set(
                                cx.background_executor()
                                    .timer(Duration::from_millis(50))
                                    .fuse(),
                            );
                        }
                    }
                };
                let received = match received {
                    Ok(received) => received,
                    Err(error) => break Err(error),
                };

                if store_cookies {
                    cookie_store.update(cx, |cookie_store, cx| {
                        cookie_store.store_response_cookies(
                            received
                                .headers()
                                .get_all(http::header::SET_COOKIE)
                                .iter()
                                .map(|header| String::from_utf8_lossy(header.as_bytes())),
                            &request_url,
                            cx,
                        );
                    });
                }

                let status_code = received.status();
                if !matches!(
                    status_code,
                    StatusCode::MOVED_PERMANENTLY
                        | StatusCode::FOUND
                        | StatusCode::SEE_OTHER
                        | StatusCode::TEMPORARY_REDIRECT
                        | StatusCode::PERMANENT_REDIRECT
                ) {
                    break Ok(received);
                }

                let Some(location) = received
                    .headers()
                    .get(http::header::LOCATION)
                    .and_then(|location| std::str::from_utf8(location.as_bytes()).ok())
                    .and_then(|location| request_url.join(location).ok())
                else {
                    break Ok(received);
                };
                if redirect_count == MAX_REDIRECTS {
                    break Err(anyhow!("too many redirects"));
                }
                if location.scheme() != "http" && location.scheme() != "https" {
                    break Err(anyhow!(
                        "redirect to {location} has an unsupported URL scheme"
                    ));
                }
                redirect_count += 1;

                if status_code == StatusCode::SEE_OTHER
                    || (matches!(
                        status_code,
                        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND
                    ) && request_method == Method::POST)
                {
                    if request_method != Method::HEAD {
                        request_method = Method::GET;
                    }
                    request_body = None;
                    request_headers.retain(|(name, _)| {
                        ![
                            "content-type",
                            "content-length",
                            "content-encoding",
                            "transfer-encoding",
                        ]
                        .iter()
                        .any(|header| name.eq_ignore_ascii_case(header))
                    });
                }

                if location.host_str() != request_url.host_str()
                    || location.port_or_known_default() != request_url.port_or_known_default()
                    || location.scheme() != request_url.scheme()
                {
                    request_headers.retain(|(name, _)| {
                        ![
                            "authorization",
                            "cookie",
                            "cookie2",
                            "proxy-authorization",
                            "www-authenticate",
                        ]
                        .iter()
                        .any(|header| name.eq_ignore_ascii_case(header))
                    });
                }

                if location.scheme() != "http" || request_url.scheme() != "https" {
                    let mut referer = request_url.clone();
                    referer
                        .set_username("")
                        .expect("http URL should accept a username");
                    referer
                        .set_password(None)
                        .expect("http URL should accept a password");
                    referer.set_fragment(None);
                    request_headers.retain(|(name, _)| !name.eq_ignore_ascii_case("referer"));
                    request_headers.push(("Referer".to_string(), referer.to_string()));
                }

                request_url = location;
            };

            let mut received = match send_result {
                Ok(received) => received,
                Err(error) => {
                    let causes = error
                        .chain()
                        .skip(1)
                        .map(|cause| format!("  - {cause}"))
                        .collect::<Vec<_>>();
                    let payload = if causes.is_empty() {
                        format!("Error: {error}")
                    } else {
                        format!("Error: {error}\n\nCaused by:\n{}", causes.join("\n"))
                    };
                    response.update(cx, |response, cx| {
                        response.set_state(
                            request_id,
                            ResponseState::Error {
                                bytes_received: 0,
                                elapsed_duration: request_started_at.elapsed(),
                            },
                            cx,
                        );
                        response.set_payload(request_id, payload, None, None, cx);
                    });
                    return;
                }
            };

            let status_code = received.status();
            let response_headers = response_headers(received.headers());
            let response_cookies = response_cookies(received.headers());
            let still_active = response.update(cx, |response, cx| {
                response.set_headers(request_id, response_headers, cx)
                    && response.set_cookies(request_id, response_cookies, cx)
            });
            if !still_active {
                return;
            }

            let content_type = received
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|content_type| content_type.to_str().ok())
                .map(str::to_owned);
            let language_name = content_type.as_deref().and_then(|content_type| {
                let media_type = content_type.split(';').next()?.trim();
                let media_type_lowercase = media_type.to_ascii_lowercase();

                if media_type.eq_ignore_ascii_case("application/json")
                    || media_type.eq_ignore_ascii_case("text/json")
                    || media_type_lowercase.ends_with("+json")
                {
                    Some("JSON")
                } else if media_type.eq_ignore_ascii_case("text/html") {
                    Some("HTML")
                } else if media_type.eq_ignore_ascii_case("application/xml")
                    || media_type.eq_ignore_ascii_case("text/xml")
                    || media_type_lowercase.ends_with("+xml")
                {
                    Some("XML")
                } else {
                    None
                }
            });
            let language = language_name.map(|language_name| {
                let languages = languages.clone();
                cx.background_spawn(async move {
                    match languages.language_for_name(language_name).await {
                        Ok(language) => Some(language),
                        Err(error) => {
                            log::error!("Failed to load {language_name} language: {error:?}");
                            None
                        }
                    }
                })
            });
            let mut bytes_received = 0_u64;
            let mut payload = Vec::new();
            let mut buffer = [0; 8192];
            let mut read_error = None;

            loop {
                let read_response_body = received.body_mut().read(&mut buffer).fuse();
                futures::pin_mut!(read_response_body);

                futures::select_biased! {
                    read_result = read_response_body => {
                        match read_result {
                            Ok(0) => break,
                            Ok(chunk) => {
                                if let Ok(chunk_len) = u64::try_from(chunk) {
                                    bytes_received =
                                        bytes_received.saturating_add(chunk_len);
                                } else {
                                    bytes_received = u64::MAX;
                                }
                                payload.extend_from_slice(
                                    buffer
                                        .get(..chunk)
                                        .expect("read chunk should fit in buffer"),
                                );
                            }
                            Err(error) => {
                                read_error = Some(error);
                                break;
                            }
                        }
                    }
                    () = progress_timer => {
                        let still_active = response.update(cx, |response, cx| {
                            response.set_state(
                                request_id,
                                ResponseState::Fetching {
                                    bytes_received,
                                    elapsed_duration: request_started_at.elapsed(),
                                },
                                cx,
                            )
                        });
                        if !still_active {
                            return;
                        }

                        progress_timer.set(
                            cx.background_executor()
                                .timer(Duration::from_millis(50))
                                .fuse(),
                        );
                    }
                }
            }

            let elapsed_duration = request_started_at.elapsed();
            let read_succeeded = read_error.is_none();
            let (payload, response_state) = match read_error {
                Some(ref error) => (
                    format!("(failed to read response body: {error})"),
                    ResponseState::Error {
                        bytes_received,
                        elapsed_duration,
                    },
                ),
                None => (
                    String::from_utf8_lossy(&payload).into_owned(),
                    ResponseState::Completed {
                        status_code,
                        bytes_received,
                        elapsed_duration,
                    },
                ),
            };
            let pretty_payload = (read_succeeded && language_name == Some("JSON")).then(|| {
                let payload = payload.clone();
                cx.background_spawn(async move { format_json(&payload).unwrap_or(payload) })
            });
            let language = if read_succeeded {
                match language {
                    Some(language) => language.await,
                    None => None,
                }
            } else {
                None
            };
            let pretty_payload = match pretty_payload {
                Some(pretty_payload) => Some(pretty_payload.await),
                None => None,
            };

            response.update(cx, |response, cx| {
                response.set_state(request_id, response_state, cx)
                    && response.set_payload(request_id, payload, pretty_payload, language, cx)
            });
        });
        cx.notify();
    }

    fn render_invalid(&self, error: &str, cx: &mut Context<Self>) -> Div {
        gpui::div()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .w_full()
            .flex_1()
            .min_h_0()
            .gap_2()
            .p_3()
            .bg(cx.theme().colors().panel_background)
            .child(
                Text::new("Invalid Request")
                    .size(TextSize::Large)
                    .color(Color::Error),
            )
            .child(Text::new(error.to_string()).color(Color::Muted))
    }

    fn render_tab_bar(
        &self,
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active_tab = self.active_tab;
        let auth_type_dropdown = (active_tab == RequestEditorTab::Authorization).then(|| {
            let auth_type = request.http.auth_type;
            let label = auth_type.map_or("Inherit", |auth_type| auth_type.display_name());
            let request_editor = cx.weak_entity();

            let context_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                for type_option in iter::chain([None], RequestAuthType::iter().map(Some)) {
                    let request_editor = request_editor.clone();
                    let display_name =
                        type_option.map_or("Inherit", |auth_type| auth_type.display_name());
                    menu = menu.toggleable_entry(
                        display_name,
                        type_option == auth_type,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            if let Err(error) = request_editor.update(cx, |request_editor, cx| {
                                request_editor.set_auth_type(type_option, cx);
                            }) {
                                log::debug!("Failed to update request auth type: {error:?}");
                            }
                        },
                    );
                }
                menu
            });

            DropdownMenu::new("auth-type", label, context_menu)
                .variant(DropdownVariant::OutlinedGhost)
                .trigger_text_size(TextSize::Small)
                .trigger_icon(IconAsset::CaretDown)
                .anchor(Anchor::TopRight)
                .offset(gpui::point(gpui::px(0.0), gpui::px(0.5)))
        });
        let body_type_dropdown = (active_tab == RequestEditorTab::Body).then(|| {
            let body_type = request.http.body_type;
            let label = body_type.map_or("None", |body_type| body_type.display_name());
            let request_editor = cx.weak_entity();

            let context_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                for type_option in iter::chain([None], RequestBodyType::iter().map(Some)) {
                    let request_editor = request_editor.clone();
                    let display_name =
                        type_option.map_or("None", |body_type| body_type.display_name());
                    menu = menu.toggleable_entry(
                        display_name,
                        type_option == body_type,
                        IconPosition::End,
                        None,
                        move |window, cx| {
                            if let Err(error) = request_editor.update(cx, |request_editor, cx| {
                                request_editor.set_body_type(type_option, window, cx);
                            }) {
                                log::debug!("Failed to update request body type: {error:?}");
                            }
                        },
                    );
                }
                menu
            });

            DropdownMenu::new("body-type", label, context_menu)
                .variant(DropdownVariant::OutlinedGhost)
                .trigger_text_size(TextSize::Small)
                .trigger_icon(IconAsset::CaretDown)
                .anchor(Anchor::TopRight)
                .offset(gpui::point(gpui::px(0.0), gpui::px(0.5)))
        });
        let theme_colors = cx.theme().colors();
        let is_raw_body = matches!(
            request.http.body_type,
            Some(
                RequestBodyType::Text
                    | RequestBodyType::Json
                    | RequestBodyType::Html
                    | RequestBodyType::Xml
            )
        );
        let has_raw_body_content = is_raw_body
            && request
                .http
                .body
                .as_ref()
                .is_some_and(|body| !body.is_empty(cx));
        let has_auth = matches!(
            request.http.auth_type,
            Some(RequestAuthType::Basic | RequestAuthType::Bearer)
        );

        let render_tab =
            |id: ElementId, active: bool, title: SharedString, tab: RequestEditorTab| {
                let theme_colors = cx.theme().colors();
                let text_color = if active {
                    Color::Custom(theme_colors.panel_tab_active_foreground)
                } else {
                    Color::Custom(theme_colors.panel_tab_inactive_foreground)
                };
                let rows = match tab {
                    RequestEditorTab::Parameters => request.http.params.as_slice(),
                    RequestEditorTab::Headers => request.http.headers.as_slice(),
                    RequestEditorTab::Body
                        if request.http.body_type == Some(RequestBodyType::FormUrlEncoded) =>
                    {
                        request.http.form_url_encoded.as_slice()
                    }
                    RequestEditorTab::Authorization
                    | RequestEditorTab::Body
                    | RequestEditorTab::Settings => &[],
                };
                let count = match tab {
                    RequestEditorTab::Settings => RequestSetting::iter()
                        .filter(|setting| setting.value(&request.http.settings).is_some())
                        .count(),
                    RequestEditorTab::Parameters
                    | RequestEditorTab::Authorization
                    | RequestEditorTab::Headers
                    | RequestEditorTab::Body => rows
                        .iter()
                        .filter(|row| !row.disabled && !row.is_empty(cx))
                        .count(),
                };

                gpui::div()
                    .id(id.clone())
                    .debug_selector(|| format!("TAB-{id}"))
                    .relative()
                    .flex_none()
                    .flex()
                    .items_center()
                    .h_full()
                    .min_w(DynamicSpacing::Base48.px(cx))
                    .px(DynamicSpacing::Base08.px(cx))
                    .cursor_pointer()
                    .on_click(cx.listener(move |request_editor, _, _, cx| {
                        cx.stop_propagation();
                        if request_editor.active_tab != tab {
                            request_editor.active_tab = tab;
                            cx.notify();
                        }
                    }))
                    .child(
                        gpui::div()
                            .relative()
                            .flex()
                            .items_center()
                            .gap_1()
                            .h_full()
                            .when(active, |this| {
                                this.child(
                                    gpui::div()
                                        .absolute()
                                        .left_0()
                                        .right_0()
                                        .bottom_0()
                                        .h(DynamicSpacing::Base01.px(cx))
                                        .bg(theme_colors.panel_tab_active_foreground),
                                )
                            })
                            .child(
                                Text::new(title)
                                    .size(TextSize::Small)
                                    .line_height_style(LineHeightStyle::Compact)
                                    .weight(FontWeight::MEDIUM)
                                    .color(text_color)
                                    .single_line(),
                            )
                            .when(count > 0, |this| {
                                this.child(
                                    gpui::div()
                                        .flex_none()
                                        .px_1()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(theme_colors.element_background)
                                        .tabular_figures(cx)
                                        .child(
                                            Text::new(count.to_string())
                                                .size(TextSize::XSmall)
                                                .line_height_style(LineHeightStyle::Compact)
                                                .color(text_color)
                                                .single_line(),
                                        ),
                                )
                            })
                            .when(
                                (tab == RequestEditorTab::Authorization && has_auth)
                                    || (tab == RequestEditorTab::Body && has_raw_body_content),
                                |this| {
                                    this.child(
                                        Indicator::dot()
                                            .color(Color::Muted)
                                            .size(ui::rems_from_px(4.0_f32)),
                                    )
                                },
                            ),
                    )
            };

        gpui::div()
            .id("request-editor-tabs")
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(DynamicSpacing::Base36.px(cx))
            .pl_1()
            .pr_2()
            .border_y_1()
            .border_color(theme_colors.border)
            .bg(theme_colors.panel_tab_bar_background)
            .child(render_tab(
                ElementId::Name("parameters-tab".into()),
                active_tab == RequestEditorTab::Parameters,
                "Parameters".into(),
                RequestEditorTab::Parameters,
            ))
            .child(render_tab(
                ElementId::Name("authorization-tab".into()),
                active_tab == RequestEditorTab::Authorization,
                "Authorization".into(),
                RequestEditorTab::Authorization,
            ))
            .child(render_tab(
                ElementId::Name("headers-tab".into()),
                active_tab == RequestEditorTab::Headers,
                "Headers".into(),
                RequestEditorTab::Headers,
            ))
            .child(render_tab(
                ElementId::Name("body-tab".into()),
                active_tab == RequestEditorTab::Body,
                "Body".into(),
                RequestEditorTab::Body,
            ))
            .child(render_tab(
                ElementId::Name("settings-tab".into()),
                active_tab == RequestEditorTab::Settings,
                "Settings".into(),
                RequestEditorTab::Settings,
            ))
            .when_some(
                auth_type_dropdown.or(body_type_dropdown),
                |this, type_dropdown| {
                    this.child(gpui::div().flex_1().min_w_0())
                        .child(gpui::div().flex_none().child(type_dropdown))
                },
            )
            .into_any_element()
    }

    fn render_tab_content(
        &self,
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.active_tab {
            RequestEditorTab::Parameters => {
                self.render_kv_section(&request.http.params, RequestKvKind::Param, window, cx)
            }
            RequestEditorTab::Authorization => self.render_auth(request, window, cx),
            RequestEditorTab::Headers => {
                self.render_kv_section(&request.http.headers, RequestKvKind::Header, window, cx)
            }
            RequestEditorTab::Body => self.render_body(request, window, cx),
            RequestEditorTab::Settings => self.render_settings(request, window, cx),
        }
    }

    fn render_kv_section(
        &self,
        rows: &[KeyValueRow],
        kind: RequestKvKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let checkbox = ui::checkbox(
                    (kind.checkbox_id(), index),
                    ToggleState::from(!row.disabled),
                )
                .on_click(cx.listener(
                    move |request_editor, new_state: &ToggleState, _, cx| {
                        let disabled = !new_state.selected();
                        if let RequestEditorState::Ready(request) = &mut request_editor.request
                            && let Some(row) = kind.rows_mut(&mut request.http).get_mut(index)
                            && row.disabled != disabled
                        {
                            row.set_disabled(disabled, cx);
                            request_editor.mark_edited(cx);
                            request_editor.update_variable_highlights(cx);
                        }
                    },
                ));
                let theme_colors = cx.theme().colors();
                let remove_button = IconButton::new((kind.remove_id(), index), IconAsset::Close)
                    .variant(ButtonVariant::Custom {
                        background: theme_colors.element_background.opacity(0.5),
                        foreground: theme_colors.button_secondary_foreground,
                        hover_background: theme_colors.button_secondary_hover_background,
                        border: theme_colors.text.opacity(0.15),
                    })
                    .size(ButtonSize::None)
                    .width(gpui::rems(1.0))
                    .height(gpui::rems(1.0))
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Remove"))
                    .on_click(cx.listener(move |request_editor, _, window, cx| {
                        let RequestEditorState::Ready(request) = &mut request_editor.request else {
                            return;
                        };
                        let rows = kind.rows_mut(&mut request.http);
                        if index >= rows.len() {
                            return;
                        }
                        rows.remove(index);
                        request_editor.input_subscriptions =
                            Self::subscribe_to_request(request, window, cx);
                        request_editor.mark_edited(cx);
                    }));

                gpui::div()
                    .id((kind.row_id(), index))
                    .flex()
                    .items_center()
                    .w_full()
                    .child(gpui::div().pr_1p5().child(checkbox))
                    .child(
                        gpui::div()
                            .flex()
                            .items_stretch()
                            .flex_1()
                            .min_w_0()
                            .gap_2p5()
                            .child(self::input_box(&row.key, row.disabled, cx).items_center())
                            .child(self::input_box(&row.value, row.disabled, cx))
                            .child(gpui::div().flex().items_center().child(remove_button)),
                    )
            })
            .collect::<Vec<_>>();
        let add_button = Button::new(kind.add_id(), kind.add_label())
            .start_icon(
                Icon::new(IconAsset::Plus)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .variant(ButtonVariant::OutlinedGhost)
            .size(ButtonSize::Medium)
            .on_click(cx.listener(move |request_editor, _, window, cx| {
                let RequestEditorState::Ready(request) = &mut request_editor.request else {
                    return;
                };

                let row = self::new_kv_row(
                    None,
                    None,
                    kind,
                    &request_editor.variable_provider,
                    window,
                    cx,
                );
                request_editor
                    .input_subscriptions
                    .push(Self::subscribe_to_editor(&row.key, window, cx));
                request_editor
                    .input_subscriptions
                    .push(Self::subscribe_to_editor(&row.value, window, cx));
                kind.rows_mut(&mut request.http).push(row);
                request_editor.mark_edited(cx);
            }));
        let scroll_handle = match kind {
            RequestKvKind::Param => &self.params_scroll_handle,
            RequestKvKind::Header => &self.headers_scroll_handle,
            RequestKvKind::FormUrlEncoded => &self.form_url_encoded_scroll_handle,
        };
        let theme_colors = cx.theme().colors();

        gpui::div()
            .flex()
            .flex_col()
            .w_full()
            .flex_1()
            .min_h_0()
            .child(
                gpui::div()
                    .id(kind.id())
                    .key_context("RequestForm")
                    .flex()
                    .flex_col()
                    .track_scroll(scroll_handle)
                    .size_full()
                    .min_w_0()
                    .overflow_y_scroll()
                    .pl_2()
                    .pr_6()
                    .gap_2()
                    .py_3()
                    .children(rows)
                    .child(gpui::div().flex().items_center().pl_1().child(add_button)),
            )
            .custom_scrollbars(
                Scrollbars::new(ScrollAxes::Vertical)
                    .id(kind.scrollbar_id())
                    .tracked_scroll_handle(scroll_handle)
                    .with_track_along(
                        ScrollAxes::Vertical,
                        theme_colors.scrollbar_track_background,
                        TrackLayout::Overlay,
                    ),
                window,
                cx,
            )
            .into_any_element()
    }

    fn render_auth(
        &self,
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fields = match request.http.auth_type {
            Some(RequestAuthType::Basic) => Some([
                ("Username", &request.http.basic_auth.username, None),
                (
                    "Password",
                    &request.http.basic_auth.password,
                    Some(("password-mask", request.http.basic_auth.password_masked)),
                ),
            ]),
            Some(RequestAuthType::Bearer) => Some([
                (
                    "Token",
                    &request.http.bearer_auth.token,
                    Some(("token-mask", request.http.bearer_auth.token_masked)),
                ),
                ("Prefix", &request.http.bearer_auth.prefix, None),
            ]),
            Some(RequestAuthType::None) | None => None,
        };
        let auth = if let Some(fields) = fields {
            gpui::div()
                .key_context("RequestForm")
                .flex()
                .flex_col()
                .w_full()
                .px_3()
                .py_3()
                .gap_3()
                .children(
                    fields
                        .into_iter()
                        .map(|(label, editor, mask)| {
                            let input = self::input_box(editor, false, cx).when_some(
                                mask,
                                |this, (id, masked)| {
                                    let (icon, tooltip) = if masked {
                                        (IconAsset::Eye, "Show")
                                    } else {
                                        (IconAsset::EyeOff, "Hide")
                                    };
                                    this.items_center().gap_2().pr_1().child(
                                        gpui::div().my_neg_0p5().child(
                                            IconButton::new(id, icon)
                                                .shape(IconButtonShape::Square)
                                                .icon_color(Color::Muted)
                                                .icon_size(IconSize::Small)
                                                .tooltip(Tooltip::text(tooltip))
                                                .on_click(cx.listener(
                                                    |request_editor, _, window, cx| {
                                                        request_editor
                                                            .toggle_auth_masked(window, cx);
                                                    },
                                                )),
                                        ),
                                    )
                                },
                            );
                            gpui::div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(Text::new(label).size(TextSize::Small).color(Color::Default))
                                .child(gpui::div().flex().child(input))
                        })
                        .collect::<Vec<_>>(),
                )
        } else {
            let (message, source) = if request.http.auth_type.is_some() {
                ("No authorization".to_string(), None)
            } else {
                let inherited_auth = self.project_path(cx).and_then(|request_path| {
                    self.project
                        .read(cx)
                        .project_config_store()
                        .read(cx)
                        .inherited_auth_for_path(&request_path)
                        .map(|(scope, auth)| (scope, auth.auth_type()))
                });
                match inherited_auth {
                    Some((scope, auth_type)) => {
                        let message = match auth_type {
                            RequestAuthType::None => "No authorization inherited from".to_string(),
                            RequestAuthType::Basic | RequestAuthType::Bearer => {
                                format!("{} inherited from", auth_type.display_name())
                            }
                        };
                        let source = match scope {
                            RequestScope::Project => ("project".to_string(), None),
                            RequestScope::Folder(folder) => (
                                folder.display(self.path_style(cx)).to_string(),
                                Some(folder.as_unix_str().to_string()),
                            ),
                        };
                        (message, Some(source))
                    }
                    None => ("No authorization inherited".to_string(), None),
                }
            };

            gpui::div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .gap_1()
                .child(Text::new(message).size(TextSize::Small).color(Color::Muted))
                .when_some(source, |this, (source, folder)| {
                    this.child(
                        Link::new(source)
                            .text_size(TextSize::Small)
                            .color(Color::Muted)
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(
                                    Box::new(OpenSettingsAt {
                                        folder: folder.clone(),
                                        tab: ProjectConfigEditorTab::Authorization,
                                    }),
                                    cx,
                                );
                            }),
                    )
                })
        };
        let theme_colors = cx.theme().colors();

        gpui::div()
            .flex()
            .flex_col()
            .w_full()
            .flex_1()
            .min_h_0()
            .bg(theme_colors.panel_background)
            .child(
                gpui::div()
                    .id("authorization")
                    .flex()
                    .flex_col()
                    .track_scroll(&self.auth_scroll_handle)
                    .size_full()
                    .min_w_0()
                    .overflow_y_scroll()
                    .child(auth),
            )
            .custom_scrollbars(
                Scrollbars::new(ScrollAxes::Vertical)
                    .id("authorization-scrollbar")
                    .tracked_scroll_handle(&self.auth_scroll_handle)
                    .with_track_along(
                        ScrollAxes::Vertical,
                        theme_colors.scrollbar_track_background,
                        TrackLayout::Overlay,
                    ),
                window,
                cx,
            )
            .into_any_element()
    }

    fn render_settings(
        &self,
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme_colors = cx.theme().colors();
        let panel_background = theme_colors.panel_background;
        let scrollbar_track_background = theme_colors.scrollbar_track_background;
        let inherited_settings = self.inherited_request_settings(cx);

        gpui::div()
            .flex()
            .flex_col()
            .w_full()
            .flex_1()
            .min_h_0()
            .bg(panel_background)
            .child(
                gpui::div()
                    .id("settings")
                    .flex()
                    .flex_col()
                    .track_scroll(&self.settings_scroll_handle)
                    .size_full()
                    .min_w_0()
                    .overflow_y_scroll()
                    .px_3()
                    .py_3()
                    .gap_3()
                    .children(
                        RequestSetting::iter()
                            .map(|setting| {
                                let (id, reset_id) = match setting {
                                    RequestSetting::SendCookies => {
                                        ("send-cookies", "send-cookies-reset")
                                    }
                                    RequestSetting::StoreCookies => {
                                        ("store-cookies", "store-cookies-reset")
                                    }
                                };
                                let value = setting.value(&request.http.settings);
                                let inherited = inherited_settings.resolved_setting(setting);
                                let checked = value.unwrap_or(inherited.value);
                                let is_inherited = value.is_none() && inherited.scope.is_some();
                                let source = match (value, &inherited.scope) {
                                    (Some(_), _) => Some(
                                        IconButton::new(reset_id, IconAsset::Undo)
                                            .shape(IconButtonShape::Square)
                                            .icon_color(Color::Muted)
                                            .size(ButtonSize::None)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text("Reset"))
                                            .on_click(cx.listener(
                                                move |request_editor, _, _, cx| {
                                                    request_editor
                                                        .set_request_setting(setting, None, cx);
                                                },
                                            ))
                                            .into_any_element(),
                                    ),
                                    (None, Some(scope)) => {
                                        let (source, folder) = match scope {
                                            RequestScope::Project => {
                                                ("project".to_string(), None)
                                            }
                                            RequestScope::Folder(folder) => (
                                                folder.display(self.path_style(cx)).to_string(),
                                                Some(folder.as_unix_str().to_string()),
                                            ),
                                        };
                                        Some(
                                            gpui::div()
                                                .flex()
                                                .items_baseline()
                                                .gap_1()
                                                .opacity(0.7)
                                                .child(
                                                    Text::new("Inherited from")
                                                        .size(TextSize::Small)
                                                        .color(Color::Muted),
                                                )
                                                .child(
                                                    Link::new(source)
                                                        .text_size(TextSize::Small)
                                                        .color(Color::Muted)
                                                        .on_click(move |_, window, cx| {
                                                            window.dispatch_action(
                                                                Box::new(OpenSettingsAt {
                                                                    folder: folder.clone(),
                                                                    tab: ProjectConfigEditorTab::Settings,
                                                                }),
                                                                cx,
                                                            );
                                                        }),
                                                )
                                                .into_any_element(),
                                        )
                                    }
                                    (None, None) => None,
                                };

                                gpui::div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        gpui::div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .min_w_0()
                                            .child(
                                                gpui::div()
                                                    .flex()
                                                    .map(|this| {
                                                        if is_inherited {
                                                            this.items_baseline()
                                                        } else {
                                                            this.items_center()
                                                        }
                                                    })
                                                    .gap_2()
                                                    .child(
                                                        Text::new(setting.display_name())
                                                            .color(Color::Default),
                                                    )
                                                    .children(source),
                                            )
                                            .child(
                                                Text::new(setting.description())
                                                    .size(TextSize::Small)
                                                    .color(Color::Muted),
                                            ),
                                    )
                                    .child(
                                        Checkbox::new(id, ToggleState::from(checked)).on_click(
                                            cx.listener(
                                                move |request_editor,
                                                      toggle_state: &ToggleState,
                                                      _,
                                                      cx| {
                                                    request_editor.set_request_setting(
                                                        setting,
                                                        Some(toggle_state.selected()),
                                                        cx,
                                                    );
                                                },
                                            ),
                                        ),
                                    )
                            })
                            .collect::<Vec<_>>(),
                    ),
            )
            .custom_scrollbars(
                Scrollbars::new(ScrollAxes::Vertical)
                    .id("settings-scrollbar")
                    .tracked_scroll_handle(&self.settings_scroll_handle)
                    .with_track_along(
                        ScrollAxes::Vertical,
                        scrollbar_track_background,
                        TrackLayout::Overlay,
                    ),
                window,
                cx,
            )
            .into_any_element()
    }

    fn render_body(
        &self,
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body_type = request.http.body_type;
        let body = match body_type {
            Some(
                RequestBodyType::Text
                | RequestBodyType::Json
                | RequestBodyType::Html
                | RequestBodyType::Xml,
            ) => request.http.body.as_ref().map(|body| {
                gpui::div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .child(body.editor())
                    .into_any_element()
            }),
            Some(RequestBodyType::FormUrlEncoded) => Some(self.render_kv_section(
                &request.http.form_url_encoded,
                RequestKvKind::FormUrlEncoded,
                window,
                cx,
            )),
            None => Some(
                gpui::div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Text::new("No request body")
                            .size(TextSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
            ),
        };
        let theme_colors = cx.theme().colors();

        gpui::div()
            .id("body")
            .flex()
            .flex_col()
            .w_full()
            .flex_1()
            .min_h_0()
            .bg(theme_colors.panel_background)
            .children(body)
            .into_any_element()
    }

    fn render_request(
        &self,
        request: &Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let url = request.http.url.clone();
        let request_method_menu = {
            let available_request_methods = [
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
                Method::HEAD,
                Method::OPTIONS,
                Method::QUERY,
            ];
            let selected_request_method = request.http.method.clone();
            let request_editor = cx.weak_entity();

            ContextMenu::build(window, cx, move |menu, _, _| {
                let mut menu = menu;
                for request_method in available_request_methods {
                    let toggled = request_method == selected_request_method;
                    let request_editor = request_editor.clone();
                    let request_method_for_handler = request_method.clone();
                    menu = menu.toggleable_entry(
                        request_method.as_str().to_owned(),
                        toggled,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            if let Err(error) = request_editor.update(cx, |request_editor, cx| {
                                let mut edited = false;
                                if let RequestEditorState::Ready(request) =
                                    &mut request_editor.request
                                    && request.http.method != request_method_for_handler
                                {
                                    request.http.method = request_method_for_handler.clone();
                                    edited = true;
                                }

                                if edited {
                                    request_editor.mark_edited(cx);
                                }
                            }) {
                                log::debug!("Failed to update request method: {error:?}");
                            }
                        },
                    );
                }
                menu
            })
        };
        let is_fetching = self.is_fetching(cx);
        let theme_colors = cx.theme().colors();
        let button_variant = if is_fetching {
            ButtonVariant::Custom {
                background: theme_colors.element_background,
                foreground: theme_colors.button_secondary_foreground,
                hover_background: theme_colors.element_background,
                border: gpui::transparent_black(),
            }
        } else {
            ButtonVariant::Custom {
                background: theme_colors.text_accent.opacity(0.8),
                foreground: theme_colors.surface_background,
                hover_background: theme_colors.text_accent.opacity(0.8),
                border: gpui::transparent_black(),
            }
        };

        gpui::div()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .w_full()
            .flex_1()
            .min_h_0()
            .bg(theme_colors.panel_background)
            .child(
                gpui::div()
                    .flex()
                    .items_center()
                    .w_full()
                    .px_3()
                    .py_3()
                    .gap_2()
                    .key_context("RequestUrl")
                    .on_action(cx.listener(
                        move |request_editor, _: &actions::workspace::SendRequest, window, cx| {
                            request_editor.unpreview_tab(cx);
                            request_editor.send_request(window, cx);
                        },
                    ))
                    .child(
                        DropdownMenu::new(
                            "request-method",
                            request.http.method.as_str().to_owned(),
                            request_method_menu,
                        )
                        .variant(DropdownVariant::OutlinedGhost)
                        .attach(Anchor::BottomLeft)
                        .offset(gpui::point(gpui::px(0.0), gpui::px(0.5)))
                        .trigger_size(ButtonSize::Large),
                    )
                    .child(gpui::div().flex_1().child(url))
                    .child(
                        Button::new(
                            "request-send-cancel",
                            if is_fetching { "Cancel" } else { "Send" },
                        )
                        .variant(button_variant)
                        .size(ButtonSize::Large)
                        .width(ui::rems_from_px(64.0_f32))
                        .font_weight(FontWeight::MEDIUM)
                        .on_click(cx.listener(
                            move |request_editor, _, window, cx| {
                                if request_editor.is_fetching(cx) {
                                    request_editor.cancel_request(cx);
                                } else {
                                    request_editor.unpreview_tab(cx);
                                    request_editor.send_request(window, cx);
                                }
                            },
                        )),
                    ),
            )
            .child(self.render_tab_bar(request, window, cx))
            .child(self.render_tab_content(request, window, cx))
    }
}

impl EventEmitter<RequestEditorEvent> for RequestEditor {}

impl Focusable for RequestEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RequestEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.request {
            RequestEditorState::Ready(request) => self.render_request(request, window, cx),
            RequestEditorState::Invalid { error, .. } => self.render_invalid(error, cx),
        }
        .key_context("RequestEditor")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::{
        TryStreamExt,
        channel::{
            mpsc::{self, TryRecvError},
            oneshot,
        },
    };
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use indoc::indoc;
    use parking_lot::Mutex;
    use serde_json::json;
    use std::{cell::RefCell, io, rc::Rc};

    use editor::{display_map::HighlightKey, test::editor_test_context::EditorTestContext};
    use fs::{Fs, TempFs};
    use http_client::{FakeHttpClient, Response, StatusCode};
    use path::rel_path;
    use settings::{KeymapFile, SettingsStore};
    use theme::LoadThemes;
    use util_macros::path;
    use workspace::{AppState, DockPosition, Item, Root};
    use worktree::WorktreeModelHandle;

    fn init_test(app_state: Arc<AppState>, cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test_new(cx);
            cx.set_global(settings_store);
            theme::init(LoadThemes::JustBase, cx);
            workspace::init(app_state, cx);
            editor::init(cx);
            crate::init(cx);
            response_panel::init(cx);
        });
    }

    fn build_workspace<'a>(
        project: &Entity<Project>,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<ResponsePanel>,
        &'a mut VisualTestContext,
    ) {
        let project = project.clone();
        let (root, cx) = cx.add_window_view(move |window, cx| {
            Root::new(cx.new(|cx| Workspace::test_new(project, window, cx)))
        });
        let workspace = root.update_in(cx, |root, _, _| root.workspace().clone());
        let response_panel = workspace.update_in(cx, |workspace, window, cx| {
            let response_panel = cx.new(|cx| ResponsePanel::new(window, cx));
            workspace.add_panel(response_panel.clone(), DockPosition::Bottom, window, cx);
            response_panel
        });

        (workspace, response_panel, cx)
    }

    fn completion_menu_entries(editor: &Editor) -> Vec<[String; 3]> {
        let context_menu = editor.context_menu().borrow();
        let Some(menu) = context_menu.as_ref() else {
            panic!("expected completions menu");
        };
        let completions = menu.completions.borrow();
        let entries = menu.entries.borrow();
        entries
            .iter()
            .map(|string_match| {
                let completion = &completions[string_match.candidate_id];
                let documentation = completion.documentation.as_ref().unwrap();
                [
                    completion.label.text.clone(),
                    documentation.plain_text.to_string(),
                    documentation.single_line.to_string(),
                ]
            })
            .collect()
    }

    #[gpui::test]
    async fn test_send_request_respects_disabled(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = oneshot::channel();
        let tx = Mutex::new(Some(tx));

        let http_client = FakeHttpClient::create(move |request| {
            assert_eq!(request.uri().path(), "/search");
            assert_eq!(request.uri().query(), Some("query=zaku&test=1"));
            assert_eq!(
                request
                    .headers()
                    .get("Content-Type")
                    .and_then(|value| value.to_str().ok()),
                Some("application/json")
            );
            assert!(request.headers().get("X-Debug").is_none());
            let tx = tx.lock().take().unwrap();

            async move {
                let mut body = request.into_body();
                let mut data = String::new();
                body.read_to_string(&mut data).await.unwrap();
                assert_eq!(
                    data,
                    indoc! {r#"
                        {
                          "query": "zaku"
                        }"#}
                );
                tx.send(()).unwrap();

                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(AsyncBody::empty())
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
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
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(rx.try_recv().unwrap(), Some(()));
    }

    #[gpui::test]
    async fn test_send_request_with_variables(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = oneshot::channel();
        let tx = Mutex::new(Some(tx));

        let http_client = FakeHttpClient::create(move |request| {
            assert_eq!(request.uri().host(), Some("api.zaku.dev"));
            assert_eq!(request.uri().path(), "/search");
            assert_eq!(
                request.uri().query(),
                Some("query=hello+world&filter%5Bstatus%5D=active")
            );
            assert_eq!(
                request
                    .headers()
                    .get("Content-Type")
                    .and_then(|value| value.to_str().ok()),
                Some("application/json")
            );
            assert_eq!(
                request
                    .headers()
                    .get("Authorization")
                    .and_then(|value| value.to_str().ok()),
                Some("Bearer test-token")
            );
            let tx = tx.lock().take().unwrap();

            async move {
                let mut body = request.into_body();
                let mut data = String::new();
                body.read_to_string(&mut data).await.unwrap();
                assert_eq!(
                    data,
                    indoc! {r#"
                        {
                          "user_id": "1"
                        }"#}
                );
                tx.send(()).unwrap();

                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(AsyncBody::empty())
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [
                          { name = "base_url", value = "https://api.zaku.dev" },
                          { name = "query", value = "hello world" },
                          { name = "filter_field", value = "status" },
                          { name = "filter_value", value = "active" },
                          { name = "token", value = "test-token" },
                          { name = "user_id", value = "1" }
                        ]
                    "#},
                },
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "POST"
                        url = "{{base_url}}/search"
                        params = [
                          { name = "query", value = "{{query}}" },
                          { name = "filter[{{filter_field}}]", value = "{{filter_value}}" }
                        ]
                        headers = [
                          { name = "Content-Type", value = "application/json" },
                          { name = "Authorization", value = "Bearer {{token}}" }
                        ]
                        body = {
                          type = "json",
                          data = """
                        {
                          "user_id": "{{user_id}}"
                        }"""
                        }
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(rx.try_recv().unwrap(), Some(()));
    }

    #[gpui::test]
    async fn test_send_request_with_auth(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            assert_eq!(request.headers().get_all("Authorization").iter().count(), 1);
            let headers = request.headers().clone();
            let tx = tx.clone();

            async move {
                tx.unbounded_send(headers).unwrap();

                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(AsyncBody::empty())
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [
                          { name = "username", value = "test-user" },
                          { name = "password", value = "test-password" },
                          { name = "token", value = "test-token" }
                        ]
                    "#},
                },
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/1"
                        auth = { type = "basic", username = "{{username}}", password = "{{password}}" }
                        headers = [
                          { name = "Content-Type", value = "application/json" },
                          { name = "authorization", value = "Bearer {{token}}" }
                        ]
                    "#},
                    "req2.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/1"
                        auth = { type = "bearer", token = "{{token}} ", prefix = "Bot " }
                    "#},
                    "req3.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/1"
                        auth = { type = "bearer", token = "{{token}}", prefix = "" }
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(
            headers
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Basic dGVzdC11c2VyOnRlc3QtcGFzc3dvcmQ=")
        );

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req2.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bot test-token")
        );

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req3.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok()),
            Some("test-token")
        );
    }

    #[gpui::test]
    async fn test_send_request_with_inherited_auth(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            let headers = request.headers().clone();
            let tx = tx.clone();

            async move {
                tx.unbounded_send(headers).unwrap();

                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(AsyncBody::empty())
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [{ name = "token", value = "test-token" }]
                    "#},
                },
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            auth = { type = "bearer", token = "{{token}}" }
                        "#},
                    },
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/1"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer test-token")
        );

        let tab_bounds = cx.debug_bounds("TAB-authorization-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let button_bounds = cx.debug_bounds("BUTTON-auth-type").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        // Popover menus defer focus until the second frame.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        let menu_item_bounds = cx.debug_bounds("MENU_ITEM-None").unwrap();
        cx.simulate_click(menu_item_bounds.center(), Modifiers::default());
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(headers.get("Authorization"), None);
    }

    #[gpui::test]
    async fn test_send_request_with_cookies(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            let path = request.uri().path().to_string();
            let headers = request.headers().clone();
            let tx = tx.clone();

            async move {
                let response = match path.as_str() {
                    "/session" => Response::builder()
                        .status(StatusCode::FOUND)
                        .header("Location", "/users/1")
                        .header("Set-Cookie", "session=server; Path=/; Secure; HttpOnly")
                        .body(AsyncBody::empty())
                        .unwrap(),
                    _ => Response::builder()
                        .status(StatusCode::OK)
                        .body(AsyncBody::empty())
                        .unwrap(),
                };
                tx.unbounded_send((path, headers)).unwrap();

                Ok(response)
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/session"
                    "#},
                    "req2.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/2"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/session");
        assert_eq!(headers.get("Cookie"), None);
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/users/1");
        assert_eq!(
            headers.get("Cookie").and_then(|value| value.to_str().ok()),
            Some("session=server")
        );

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req2.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/users/2");
        assert_eq!(
            headers.get("Cookie").and_then(|value| value.to_str().ok()),
            Some("session=server")
        );
    }

    #[gpui::test]
    async fn test_send_request_with_cookie_header(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            let path = request.uri().path().to_string();
            let headers = request.headers().clone();
            let tx = tx.clone();

            async move {
                let response = match path.as_str() {
                    "/session" => Response::builder()
                        .status(StatusCode::OK)
                        .header("Set-Cookie", "session=server")
                        .header("Set-Cookie", "lang=en")
                        .header("Set-Cookie", "theme=light; Path=/settings")
                        .body(AsyncBody::empty())
                        .unwrap(),
                    _ => Response::builder()
                        .status(StatusCode::OK)
                        .body(AsyncBody::empty())
                        .unwrap(),
                };
                tx.unbounded_send((path, headers)).unwrap();

                Ok(response)
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/session"
                    "#},
                    "req2.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/settings"
                        headers = [{ name = "Cookie", value = "session=client" }]
                    "#},
                    "req3.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/1"
                        headers = [{ name = "Cookie", value = "" }]
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/session");
        assert_eq!(headers.get("Cookie"), None);

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req2.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/settings");
        assert_eq!(
            headers.get("Cookie").and_then(|value| value.to_str().ok()),
            Some("session=client; theme=light; lang=en")
        );

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req3.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/users/1");
        assert_eq!(
            headers.get("Cookie").and_then(|value| value.to_str().ok()),
            Some("session=server; lang=en")
        );
    }

    #[gpui::test]
    async fn test_send_request_with_cookie_settings(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            let path = request.uri().path().to_string();
            let headers = request.headers().clone();
            let tx = tx.clone();

            async move {
                let response = match path.as_str() {
                    "/session" => Response::builder()
                        .status(StatusCode::FOUND)
                        .header("Location", "/users/1")
                        .header("Set-Cookie", "session=server")
                        .body(AsyncBody::empty())
                        .unwrap(),
                    _ => Response::builder()
                        .status(StatusCode::OK)
                        .body(AsyncBody::empty())
                        .unwrap(),
                };
                tx.unbounded_send((path, headers)).unwrap();

                Ok(response)
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {"
                            [meta]
                            version = 1

                            [request]
                            settings = { send_cookies = false, store_cookies = false }
                        "},
                    },
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/session"
                    "#},
                    "req2.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/2"
                        headers = [{ name = "Cookie", value = "session=client" }]
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());
        let url = Url::parse("https://api.zaku.dev/").unwrap();

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/session");
        assert_eq!(headers.get("Cookie"), None);
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/users/1");
        assert_eq!(headers.get("Cookie"), None);
        project.read_with(cx, |project, cx| {
            assert_eq!(
                project
                    .cookie_store()
                    .read(cx)
                    .request_cookies(&url)
                    .collect::<Vec<_>>(),
                Vec::<(&str, &str)>::new()
            );
        });

        temp_fs
            .write(
                &project_path.join(path!("foo/.zaku/folder.toml")),
                indoc! {b"
                    [meta]
                    version = 1

                    [request]
                    settings = { send_cookies = false }
                "},
            )
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;
        cx.run_until_parked();

        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/session");
        assert_eq!(headers.get("Cookie"), None);
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/users/1");
        assert_eq!(headers.get("Cookie"), None);
        project.read_with(cx, |project, cx| {
            assert_eq!(
                project
                    .cookie_store()
                    .read(cx)
                    .request_cookies(&url)
                    .collect::<Vec<_>>(),
                vec![("session", "server")]
            );
        });

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req2.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/users/2");
        assert_eq!(
            headers.get("Cookie").and_then(|value| value.to_str().ok()),
            Some("session=client")
        );

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        let tab_bounds = cx.debug_bounds("TAB-settings-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-send-cookies").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (path, headers) = rx.try_recv().unwrap();
        assert_eq!(path, "/session");
        assert_eq!(
            headers.get("Cookie").and_then(|value| value.to_str().ok()),
            Some("session=server")
        );
    }

    #[gpui::test]
    async fn test_send_request_follows_redirects(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            let tx = tx.clone();

            async move {
                let method = request.method().to_string();
                let uri = request.uri().to_string();
                let response = match request.uri().path() {
                    "/form" => Response::builder()
                        .status(StatusCode::SEE_OTHER)
                        .header("Location", "/result")
                        .body(AsyncBody::empty())
                        .unwrap(),
                    "/moved" => Response::builder()
                        .status(StatusCode::FOUND)
                        .header("Location", "https://cdn.zaku.dev/users/1")
                        .body(AsyncBody::empty())
                        .unwrap(),
                    "/upload" => Response::builder()
                        .status(StatusCode::PERMANENT_REDIRECT)
                        .header("Location", "/v2/upload")
                        .body(AsyncBody::empty())
                        .unwrap(),
                    "/loop" => Response::builder()
                        .status(StatusCode::FOUND)
                        .header("Location", "/loop")
                        .body(AsyncBody::empty())
                        .unwrap(),
                    _ => Response::builder()
                        .status(StatusCode::OK)
                        .body(AsyncBody::empty())
                        .unwrap(),
                };
                let headers = request.headers().clone();
                let mut body = request.into_body();
                let mut data = String::new();
                body.read_to_string(&mut data).await.unwrap();
                tx.unbounded_send((method, uri, headers, data)).unwrap();

                Ok(response)
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "POST"
                        url = "https://api.zaku.dev/form"
                        headers = [
                          { name = "Content-Type", value = "application/json" },
                          { name = "Authorization", value = "Bearer test-token" }
                        ]
                        body = {
                          type = "json",
                          data = """
                        {
                          "user_id": "1"
                        }"""
                        }
                    "#},
                    "req2.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/moved"
                        headers = [
                          { name = "Authorization", value = "Bearer test-token" },
                          { name = "Cookie", value = "session=client" }
                        ]
                    "#},
                    "req3.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "POST"
                        url = "https://api.zaku.dev/upload"
                        headers = [{ name = "Content-Type", value = "application/json" }]
                        body = {
                          type = "json",
                          data = """
                        {
                          "user_id": "1"
                        }"""
                        }
                    "#},
                    "req4.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/loop"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, response_panel, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (method, uri, headers, data) = rx.try_recv().unwrap();
        assert_eq!(method, "POST");
        assert_eq!(uri, "https://api.zaku.dev/form");
        assert_eq!(
            headers
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            data,
            indoc! {r#"
                {
                  "user_id": "1"
                }"#}
        );
        let (method, uri, headers, data) = rx.try_recv().unwrap();
        assert_eq!(method, "GET");
        assert_eq!(uri, "https://api.zaku.dev/result");
        assert_eq!(headers.get("Content-Type"), None);
        assert_eq!(
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer test-token")
        );
        assert_eq!(
            headers.get("Referer").and_then(|value| value.to_str().ok()),
            Some("https://api.zaku.dev/form")
        );
        assert_eq!(data, "");

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req2.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (method, uri, headers, _) = rx.try_recv().unwrap();
        assert_eq!(method, "GET");
        assert_eq!(uri, "https://api.zaku.dev/moved");
        assert_eq!(
            headers.get("Cookie").and_then(|value| value.to_str().ok()),
            Some("session=client")
        );
        let (method, uri, headers, _) = rx.try_recv().unwrap();
        assert_eq!(method, "GET");
        assert_eq!(uri, "https://cdn.zaku.dev/users/1");
        assert_eq!(headers.get("Authorization"), None);
        assert_eq!(headers.get("Cookie"), None);
        assert_eq!(
            headers.get("Referer").and_then(|value| value.to_str().ok()),
            Some("https://api.zaku.dev/moved")
        );

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req3.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let (method, uri, _, _) = rx.try_recv().unwrap();
        assert_eq!(method, "POST");
        assert_eq!(uri, "https://api.zaku.dev/upload");
        let (method, uri, headers, data) = rx.try_recv().unwrap();
        assert_eq!(method, "POST");
        assert_eq!(uri, "https://api.zaku.dev/v2/upload");
        assert_eq!(
            headers
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            data,
            indoc! {r#"
                {
                  "user_id": "1"
                }"#}
        );

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req4.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        for _ in 0..=MAX_REDIRECTS {
            let (_, uri, _, _) = rx.try_recv().unwrap();
            assert_eq!(uri, "https://api.zaku.dev/loop");
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        request_editor.read_with(cx, |editor, cx| {
            assert!(matches!(
                editor.response().unwrap().read(cx).state(),
                ResponseState::Error { .. }
            ));
        });
        assert_eq!(
            response_panel.read_with(cx, |panel, cx| panel.text(cx)),
            "Error: too many redirects"
        );
    }

    #[gpui::test]
    async fn test_send_request_form_url_encoded(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = oneshot::channel();
        let tx = Mutex::new(Some(tx));

        let http_client = FakeHttpClient::create(move |request| {
            assert_eq!(
                request
                    .headers()
                    .get("Content-Type")
                    .and_then(|value| value.to_str().ok()),
                Some("application/x-www-form-urlencoded")
            );
            let tx = tx.lock().take().unwrap();

            async move {
                let mut body = request.into_body();
                let mut data = String::new();
                body.read_to_string(&mut data).await.unwrap();
                assert_eq!(
                    data,
                    "foo=bar&foo=+baz&+baz+=the+quick+brown+fox%0Ajumps+over+the+lazy+dog&=bar&baz=%09+&%C3%A9=%09%E6%9D%B1%E4%BA%AC&qux=%2B%26%3D%2520&qux="
                );
                tx.send(()).unwrap();

                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(AsyncBody::empty())
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [
                          { name = "city", value = "é" },
                          { name = "reserved", value = "+&=%20" }
                        ]
                    "#},
                },
                "foo": {
                    "req1.toml": indoc! {r#"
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
                        jumps over the lazy dog"""
                            },
                            { name = "", value = "bar" },
                            { name = "baz", value = "\t " },
                            { name = "{{city}}", value = "\t東京" },
                            { name = "qux", value = "{{reserved}}" },
                            { name = "qux", value = "" }
                          ]
                        }
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(rx.try_recv().unwrap(), Some(()));
    }

    #[gpui::test]
    async fn test_send_request_empty_form_url_encoded(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            assert_eq!(request.headers().get_all("Content-Type").iter().count(), 1);
            assert_eq!(
                request
                    .headers()
                    .get("Content-Type")
                    .and_then(|value| value.to_str().ok()),
                Some("application/x-www-form-urlencoded")
            );
            let tx = tx.clone();

            async move {
                let mut body = request.into_body();
                let mut data = String::new();
                body.read_to_string(&mut data).await.unwrap();
                tx.unbounded_send(data).unwrap();

                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(AsyncBody::empty())
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "POST"
                        url = "https://api.zaku.dev/form-urlencoded"
                        body = {
                          type = "form-urlencoded",
                          data = [
                            { name = "", value = "" },
                          ]
                        }
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let data = rx.try_recv().unwrap();
        assert_eq!(data, "=");

        request_editor.update_in(cx, |editor, _, _| {
            let RequestEditorState::Ready(request) = &mut editor.request else {
                panic!("expected request editor to be ready");
            };
            request.http.form_url_encoded.clear();
        });
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let data = rx.try_recv().unwrap();
        assert_eq!(data, "");
    }

    #[gpui::test]
    async fn test_send_request_form_url_encoded_content_type(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();

        let http_client = FakeHttpClient::create(move |request| {
            assert_eq!(request.headers().get_all("Content-Type").iter().count(), 1);
            let headers = request.headers().clone();
            let tx = tx.clone();

            async move {
                let mut body = request.into_body();
                let mut data = String::new();
                body.read_to_string(&mut data).await.unwrap();
                assert_eq!(data, "foo=bar");
                tx.unbounded_send(headers).unwrap();

                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(AsyncBody::empty())
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "POST"
                        url = "https://api.zaku.dev/form-urlencoded"
                        headers = [
                          { name = "Content-Type", value = "application/x-www-form-urlencoded; charset=UTF-8" },
                          { name = "content-type", value = "text/plain" },
                          { name = "CONTENT-TYPE", value = "application/json", disabled = true },
                        ]
                        body = {
                          type = "form-urlencoded",
                          data = [
                            { name = "foo", value = "bar" },
                          ]
                        }
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, _, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(
            headers
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("text/plain")
        );

        request_editor.update_in(cx, |editor, _, cx| {
            let RequestEditorState::Ready(request) = &mut editor.request else {
                panic!("expected request editor to be ready");
            };
            for header in &mut request.http.headers {
                header.set_disabled(true, cx);
            }
        });
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(
            headers
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/x-www-form-urlencoded")
        );

        request_editor.update_in(cx, |editor, _, _| {
            let RequestEditorState::Ready(request) = &mut editor.request else {
                panic!("expected request editor to be ready");
            };
            request.http.headers.clear();
        });
        pane.update_in(cx, |pane, window, cx| {
            pane.send_request(window, cx);
        });
        cx.run_until_parked();
        let headers = rx.try_recv().unwrap();
        assert_eq!(
            headers
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/x-www-form-urlencoded")
        );
    }

    #[gpui::test]
    async fn test_cancel_request_before_headers(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();
        let http_client = FakeHttpClient::create(move |_| {
            let (response_tx, response_rx) = oneshot::channel();
            tx.unbounded_send(response_tx).unwrap();

            async move { Ok(response_rx.await.unwrap()) }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/me"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, response_panel, cx) = build_workspace(&project, cx);

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        cx.dispatch_action(actions::workspace::SendRequest);
        let response_tx = rx.try_recv().unwrap();
        request_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_fetching(cx));
        });

        cx.dispatch_action(actions::workspace::SendRequest);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(!response_tx.is_canceled());

        let button_bounds = cx.debug_bounds("BUTTON-request-send-cancel").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());

        assert!(
            response_tx.is_canceled(),
            "cancel should drop the pending send future"
        );
        request_editor.read_with(cx, |editor, cx| {
            assert!(matches!(
                editor.response().unwrap().read(cx).state(),
                ResponseState::Canceled { .. }
            ));
        });

        let button_bounds = cx.debug_bounds("BUTTON-request-send-cancel").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        let response_tx = rx.try_recv().unwrap();
        request_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_fetching(cx));
        });

        let response = Response::builder()
            .status(StatusCode::OK)
            .body(AsyncBody::from("response after cancellation"))
            .unwrap();
        assert!(response_tx.send(response).is_ok());
        cx.run_until_parked();

        request_editor.read_with(cx, |editor, cx| {
            assert!(matches!(
                editor.response().unwrap().read(cx).state(),
                ResponseState::Completed {
                    status_code: StatusCode::OK,
                    ..
                }
            ));
        });
        assert_eq!(
            response_panel.read_with(cx, |panel, cx| panel.text(cx)),
            "response after cancellation"
        );
    }

    #[gpui::test]
    async fn test_cancel_request_during_body_download(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, rx) = mpsc::unbounded::<io::Result<Vec<u8>>>();
        let rx = Mutex::new(Some(rx));
        let http_client = FakeHttpClient::create(move |_| {
            let rx = rx.lock().take().unwrap();

            async move {
                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "text/plain")
                    .header("Set-Cookie", "foo=bar")
                    .body(AsyncBody::from_reader(rx.into_async_read()))
                    .unwrap())
            }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/me"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, response_panel, cx) = build_workspace(&project, cx);

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        cx.dispatch_action(actions::workspace::SendRequest);
        tx.unbounded_send(Ok(b"partial response".to_vec())).unwrap();
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();

        let elapsed_duration = request_editor.read_with(cx, |editor, cx| {
            let response = editor.response().unwrap();
            let ResponseState::Fetching {
                bytes_received,
                elapsed_duration,
            } = response.read(cx).state()
            else {
                panic!("request should still be downloading the body");
            };
            assert_eq!(*bytes_received, 16);
            *elapsed_duration
        });
        response_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.headers_list_state(cx).unwrap().item_count(), 2);
            assert_eq!(panel.cookies_list_state(cx).unwrap().item_count(), 1);
        });

        cx.dispatch_action(actions::workspace::CancelRequest);

        assert!(
            tx.is_closed(),
            "cancel should drop the response body reader"
        );
        request_editor.read_with(cx, |editor, cx| {
            let response = editor.response().unwrap();
            let ResponseState::Canceled {
                bytes_received,
                elapsed_duration: canceled_duration,
            } = response.read(cx).state()
            else {
                panic!("request should remain canceled after dropping the body reader");
            };
            assert_eq!(*bytes_received, 16);
            assert_eq!(*canceled_duration, elapsed_duration);
        });
        response_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.text(cx), "");
            assert_eq!(panel.headers_list_state(cx).unwrap().item_count(), 0);
            assert_eq!(panel.cookies_list_state(cx).unwrap().item_count(), 0);
        });
    }

    #[gpui::test]
    async fn test_cancel_request_on_editor_close(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();
        let http_client = FakeHttpClient::create(move |request| {
            let (response_tx, response_rx) = oneshot::channel();
            tx.unbounded_send((request.uri().path().to_owned(), response_tx))
                .unwrap();

            async move { Ok(response_rx.await.unwrap()) }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/req1"
                    "#},
                    "req2.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/req2"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, response_panel, cx) = build_workspace(&project, cx);

        let req1_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath::from((worktree_id, rel_path("foo/req1.toml"))),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        cx.dispatch_action(actions::workspace::SendRequest);
        let (path, req1_tx) = rx.try_recv().unwrap();
        assert_eq!(path, "/req1");

        let req2_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath::from((worktree_id, rel_path("foo/req2.toml"))),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();
        cx.dispatch_action(actions::workspace::SendRequest);
        let (path, req2_tx) = rx.try_recv().unwrap();
        assert_eq!(path, "/req2");

        cx.dispatch_action(actions::workspace::CancelRequest);
        assert!(req2_tx.is_canceled());
        req1_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_fetching(cx));
        });

        cx.dispatch_action(actions::workspace::SendRequest);
        let (path, req2_tx) = rx.try_recv().unwrap();
        assert_eq!(path, "/req2");
        req2_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_fetching(cx));
        });

        req2_editor.update_in(cx, |editor, window, cx| {
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.dispatch_action(actions::pane::CloseActiveItem::default());

        assert!(
            req2_tx.is_canceled(),
            "closing the editor should drop its pending send future"
        );
        req2_editor.read_with(cx, |editor, cx| {
            assert!(matches!(
                editor.response().unwrap().read(cx).state(),
                ResponseState::Canceled { .. }
            ));
        });
        workspace.read_with(cx, |workspace, cx| {
            let pane = workspace.pane().read(cx);
            assert_eq!(pane.items_len(), 1);
            assert_eq!(
                pane.active_item().unwrap().item_id(),
                Entity::entity_id(&req1_editor)
            );
        });

        let response = Response::builder()
            .status(StatusCode::OK)
            .body(AsyncBody::from("req1 response"))
            .unwrap();
        assert!(req1_tx.send(response).is_ok());
        cx.run_until_parked();

        assert_eq!(
            response_panel.read_with(cx, |panel, cx| panel.text(cx)),
            "req1 response"
        );
    }

    #[gpui::test]
    async fn test_escape_cancels_request(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();
        let http_client = FakeHttpClient::create(move |_| {
            let (response_tx, response_rx) = oneshot::channel();
            tx.unbounded_send(response_tx).unwrap();

            async move { Ok(response_rx.await.unwrap()) }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/me"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, response_panel, cx) = build_workspace(&project, cx);

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        cx.update(|_, cx| {
            #[cfg(target_os = "linux")]
            let key_bindings = KeymapFile::load_asset("keymaps/default_linux.jsonc", cx).unwrap();

            #[cfg(target_os = "macos")]
            let key_bindings = KeymapFile::load_asset("keymaps/default_macos.jsonc", cx).unwrap();

            #[cfg(target_os = "windows")]
            let key_bindings = KeymapFile::load_asset("keymaps/default_windows.jsonc", cx).unwrap();

            cx.bind_keys(key_bindings);
        });

        cx.dispatch_action(actions::workspace::SendRequest);
        let response_tx = rx.try_recv().unwrap();

        let focus_handle = request_editor.read_with(cx, |editor, cx| {
            let RequestEditorState::Ready(request) = &editor.request else {
                panic!("request editor should be ready");
            };
            request.http.url.focus_handle(cx)
        });
        cx.update(|window, cx| focus_handle.focus(window, cx));
        let button_bounds = cx.debug_bounds("BUTTON-request-method").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        // Popover menus defer focus until the second frame.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        assert!(cx.debug_bounds("MENU_ITEM-GET").is_some());

        cx.simulate_keystrokes("escape");
        assert!(cx.debug_bounds("MENU_ITEM-GET").is_none());
        assert!(
            !response_tx.is_canceled(),
            "escape should only dismiss the method dropdown"
        );
        request_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_fetching(cx));
        });
        cx.update(|window, cx| assert!(focus_handle.contains_focused(window, cx)));

        cx.simulate_keystrokes("escape");
        assert!(
            response_tx.is_canceled(),
            "escape should cancel when the request editor is focused"
        );

        cx.dispatch_action(actions::workspace::SendRequest);
        let response_tx = rx.try_recv().unwrap();
        response_panel.update_in(cx, |panel, window, cx| {
            panel.focus_handle(cx).focus(window, cx);
        });
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.simulate_keystrokes("escape");
        assert!(
            response_tx.is_canceled(),
            "escape should cancel when the response panel is focused"
        );

        cx.dispatch_action(actions::workspace::SendRequest);
        let response_tx = rx.try_recv().unwrap();
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(AsyncBody::from("completed response"))
            .unwrap();
        assert!(response_tx.send(response).is_ok());
        cx.run_until_parked();

        cx.simulate_keystrokes("escape");
        request_editor.read_with(cx, |editor, cx| {
            assert!(matches!(
                editor.response().unwrap().read(cx).state(),
                ResponseState::Completed {
                    status_code: StatusCode::OK,
                    ..
                }
            ));
        });
        assert_eq!(
            response_panel.read_with(cx, |panel, cx| panel.text(cx)),
            "completed response"
        );
    }

    #[gpui::test]
    async fn test_variable_completion_keys_in_request_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let (tx, mut rx) = mpsc::unbounded();
        let http_client = FakeHttpClient::create(move |_| {
            let (response_tx, response_rx) = oneshot::channel();
            tx.unbounded_send(response_tx).unwrap();

            async move { Ok(response_rx.await.unwrap()) }
        });
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), Some(http_client), cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [
                          { name = "base_url", value = "https://api.zaku.dev" },
                          { name = "token", value = "test-token" },
                          { name = "user_id", value = "1" }
                        ]
                    "#}
                },
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "POST"
                        url = "https://api.zaku.dev/me"
                        body = { type = "json", data = "" }
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        cx.update(|_, cx| {
            #[cfg(target_os = "linux")]
            let key_bindings = KeymapFile::load_asset("keymaps/default_linux.jsonc", cx).unwrap();

            #[cfg(target_os = "macos")]
            let key_bindings = KeymapFile::load_asset("keymaps/default_macos.jsonc", cx).unwrap();

            #[cfg(target_os = "windows")]
            let key_bindings = KeymapFile::load_asset("keymaps/default_windows.jsonc", cx).unwrap();

            cx.bind_keys(key_bindings);
        });

        let (url_editor, body_editor) = request_editor.read_with(cx, |editor, cx| {
            let RequestEditorState::Ready(request) = &editor.request else {
                panic!("expected request editor to be ready");
            };
            (
                request.http.url_editor(cx),
                request.http.body.as_ref().unwrap().editor(),
            )
        });
        let mut url_cx = EditorTestContext::for_editor_in(url_editor, cx);

        url_cx.update_editor(|editor, window, cx| {
            editor.set_text("", window, cx);
        });
        url_cx.simulate_input("{{ba");
        url_cx.simulate_keystrokes("enter");
        url_cx.assert_state("{{base_url}}ˇ");
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        for (keystrokes, expected_state) in [
            ("down tab", "{{token}}ˇ"),
            ("up tab", "{{user_id}}ˇ"),
            ("ctrl-n tab", "{{token}}ˇ"),
            ("ctrl-p tab", "{{user_id}}ˇ"),
            ("pagedown tab", "{{user_id}}ˇ"),
            ("pagedown pageup tab", "{{base_url}}ˇ"),
        ] {
            url_cx.update_editor(|editor, window, cx| {
                editor.set_text("", window, cx);
            });
            url_cx.simulate_input("{{");
            url_cx.simulate_keystrokes(keystrokes);
            url_cx.assert_state(expected_state);
        }

        cx.dispatch_action(actions::workspace::SendRequest);
        let response_tx = rx.try_recv().unwrap();
        url_cx.simulate_input("{{");
        url_cx.update_editor(|editor, _, _| {
            assert!(editor.has_visible_completions_menu());
        });

        url_cx.simulate_keystrokes("escape");
        url_cx.update_editor(|editor, _, _| {
            assert!(!editor.has_visible_completions_menu());
        });
        assert!(
            !response_tx.is_canceled(),
            "escape should only dismiss the completions menu"
        );

        url_cx.simulate_keystrokes("escape");
        assert!(
            response_tx.is_canceled(),
            "escape should cancel the request once the completions menu is dismissed"
        );

        let tab_bounds = cx.debug_bounds("TAB-body-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let mut body_cx = EditorTestContext::for_editor_in(body_editor, cx);
        body_cx.simulate_input("{{ba");
        body_cx.simulate_keystrokes("enter");
        body_cx.assert_state("{{base_url}}ˇ");
    }

    #[gpui::test]
    async fn test_save_from_request_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "POST"
                        url = "https://api.zaku.dev/form-urlencoded"
                        params = [
                          { name = "query", value = "zaku" },
                          { name = "debug", value = "1", disabled = true },
                          { name = "test", value = "1", disabled = false },
                        ]
                        headers = [
                          { name = "Content-Type", value = "application/x-www-form-urlencoded", disabled = true },
                          { name = "X-Debug", value = "1", disabled = true },
                        ]
                        body = {
                          type = "form-urlencoded",
                          data = [
                            { name = "foo", value = "bar" },
                            { name = "baz", value = "qux", disabled = true },
                          ]
                        }
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let (workspace, _, cx) = build_workspace(&project, cx);

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        request_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });

        request_editor.update_in(cx, |editor, window, cx| {
            let RequestEditorState::Ready(request) = &mut editor.request else {
                panic!("expected request editor to be ready");
            };
            let row = request.http.form_url_encoded.first().unwrap();
            row.key.update(cx, |editor, cx| {
                editor.set_text("bar", window, cx);
            });
            row.value.update(cx, |editor, cx| {
                editor.set_text("baz", window, cx);
            });
            let row = request.http.form_url_encoded.last().unwrap();
            row.value.update(cx, |editor, cx| {
                editor.set_text("the quick brown fox\njumps over the lazy dog", window, cx);
            });
        });

        request_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        request_editor.update_in(cx, |editor, window, cx| {
            let RequestEditorState::Ready(request) = &mut editor.request else {
                panic!("expected request editor to be ready");
            };
            request.http.url.update(cx, |field, cx| {
                field.set_value("https://api.zaku.dev/form-urlencoded/edit", window, cx);
            });
        });

        let tab_bounds = cx.debug_bounds("TAB-authorization-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let button_bounds = cx.debug_bounds("BUTTON-auth-type").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        // Popover menus defer focus until the second frame.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        let menu_item_bounds = cx.debug_bounds("MENU_ITEM-Bearer Token").unwrap();
        cx.simulate_click(menu_item_bounds.center(), Modifiers::default());
        request_editor.update_in(cx, |editor, window, cx| {
            let RequestEditorState::Ready(request) = &mut editor.request else {
                panic!("expected request editor to be ready");
            };
            request.http.bearer_auth.token.update(cx, |editor, cx| {
                editor.set_text("{{token}}", window, cx);
            });
        });
        let tab_bounds = cx.debug_bounds("TAB-settings-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-store-cookies").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        request_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });

        let saved = temp_fs
            .load("project/foo/req1.toml".as_ref())
            .await
            .unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "POST"
            url = "https://api.zaku.dev/form-urlencoded/edit"
            params = [
              { name = "query", value = "zaku" },
              { name = "debug", value = "1", disabled = true },
              { name = "test", value = "1" }
            ]
            auth = { type = "bearer", token = "{{token}}" }
            headers = [
              { name = "Content-Type", value = "application/x-www-form-urlencoded", disabled = true },
              { name = "X-Debug", value = "1", disabled = true }
            ]
            body = {
              type = "form-urlencoded",
              data = [
                { name = "bar", value = "baz" },
                {
                  name = "baz",
                  value = """
            the quick brown fox
            jumps over the lazy dog""",
                  disabled = true
                }
              ]
            }
            settings = { store_cookies = false }
        "#};
        assert_eq!(saved, expected);

        let saved_request = toml::from_str::<RequestFile>(&saved).unwrap();
        let expected_request = RequestFile {
            meta: RequestFileMeta { version: 1 },
            http: RequestFileHttp {
                method: "POST".to_string(),
                url: "https://api.zaku.dev/form-urlencoded/edit".to_string(),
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
                auth: Some(RequestAuth::Bearer {
                    token: "{{token}}".to_string(),
                    prefix: None,
                }),
                headers: vec![
                    RequestFileHeader {
                        name: "Content-Type".to_string(),
                        value: "application/x-www-form-urlencoded".to_string(),
                        disabled: true,
                    },
                    RequestFileHeader {
                        name: "X-Debug".to_string(),
                        value: "1".to_string(),
                        disabled: true,
                    },
                ],
                body: Some(RequestFileBody::FormUrlEncoded {
                    data: vec![
                        RequestFileFormField {
                            name: "bar".to_string(),
                            value: "baz".to_string(),
                            disabled: false,
                        },
                        RequestFileFormField {
                            name: "baz".to_string(),
                            value: "the quick brown fox\njumps over the lazy dog".to_string(),
                            disabled: true,
                        },
                    ],
                }),
                settings: Some(RequestSettings {
                    send_cookies: None,
                    store_cookies: Some(false),
                }),
            },
        };

        assert_eq!(saved_request, expected_request);
        assert_eq!(
            project.read_with(cx, |project, cx| {
                project
                    .entry_for_path(&request_path, cx)
                    .map(|entry| entry.is_request)
            }),
            Some(true)
        );

        let button_bounds = cx.debug_bounds("ICON_BUTTON-store-cookies-reset").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        let saved = temp_fs
            .load("project/foo/req1.toml".as_ref())
            .await
            .unwrap();
        let expected = indoc! {r#"
            [meta]
            version = 1

            [http]
            method = "POST"
            url = "https://api.zaku.dev/form-urlencoded/edit"
            params = [
              { name = "query", value = "zaku" },
              { name = "debug", value = "1", disabled = true },
              { name = "test", value = "1" }
            ]
            auth = { type = "bearer", token = "{{token}}" }
            headers = [
              { name = "Content-Type", value = "application/x-www-form-urlencoded", disabled = true },
              { name = "X-Debug", value = "1", disabled = true }
            ]
            body = {
              type = "form-urlencoded",
              data = [
                { name = "bar", value = "baz" },
                {
                  name = "baz",
                  value = """
            the quick brown fox
            jumps over the lazy dog""",
                  disabled = true
                }
              ]
            }
        "#};
        assert_eq!(saved, expected);
    }

    #[gpui::test]
    async fn test_save_conflicting_request_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/users/1"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let (workspace, _, cx) = build_workspace(&project, cx);

        let request_path = ProjectPath {
            worktree_id,
            path: Arc::from(rel_path("foo/req1.toml")),
        };

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(request_path, None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        request_editor.update_in(cx, |editor, window, cx| {
            let RequestEditorState::Ready(request) = &mut editor.request else {
                panic!("expected request editor to be ready");
            };
            request.http.url.update(cx, |field, cx| {
                field.set_value("https://api.zaku.dev/users/2", window, cx);
            });
        });

        temp_fs
            .write(
                &project_path.join(path!("foo/req1.toml")),
                indoc! {br#"
                    [meta]
                    version = 1

                    [http]
                    method = "GET"
                    url = "https://api.zaku.dev/users/me"
                "#},
            )
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        request_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
            assert!(editor.has_conflict(cx));
        });

        let save_task = workspace.update_in(cx, |workspace, window, cx| {
            workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Overwrite");
        save_task.await.unwrap();

        request_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
            assert!(!editor.has_conflict(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/foo/req1.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [http]
                method = "GET"
                url = "https://api.zaku.dev/users/2"
            "#}
        );
    }

    #[gpui::test]
    async fn test_file_handle_changed_on_rename(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "https://api.zaku.dev/me"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, _, cx) = build_workspace(&project, cx);

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/req1.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        let buffer = request_editor.read_with(cx, |editor, _| editor.buffer.clone());
        let received_file_handle_changed = Rc::new(RefCell::new(false));
        buffer.update(cx, |_, cx| {
            let received_file_handle_changed = received_file_handle_changed.clone();
            cx.subscribe(&buffer, move |_, _, event, _| {
                if matches!(event, RequestBufferEvent::FileHandleChanged) {
                    *received_file_handle_changed.borrow_mut() = true;
                }
            })
            .detach();
        });
        cx.run_until_parked();

        let entry_id = project
            .read_with(cx, |project, cx| {
                project
                    .entry_for_path(&(worktree_id, rel_path("foo/req1.toml")).into(), cx)
                    .map(|entry| entry.id)
            })
            .unwrap();
        project
            .update(cx, |project, cx| {
                project.rename_entry(
                    entry_id,
                    (worktree_id, rel_path("foo/renamed-req1.toml")).into(),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        assert!(
            *received_file_handle_changed.borrow(),
            "RequestBufferEvent::FileHandleChanged must be emitted when the open request is renamed"
        );
        assert_eq!(
            request_editor.read_with(cx, |editor, cx| editor.project_path(cx)),
            Some((worktree_id, rel_path("foo/renamed-req1.toml")).into())
        );
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(
                buffer.file().path.as_ref(),
                rel_path("foo/renamed-req1.toml")
            );
        });
        assert_eq!(
            request_editor.read_with(cx, |editor, cx| editor.title(cx).to_string()),
            "renamed-req1"
        );
    }

    #[gpui::test]
    async fn test_variable_highlights_in_request_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [
                          { name = "base_url", value = "https://api.zaku.dev" },
                          { name = "debug_level", value = "1" }
                        ]
                    "#},
                    "environments": {
                        "Dev.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [environment]
                            variables = [{ name = "token", value = "test-token" }]
                        "#}
                    }
                },
                "foo": {
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "{{server_url}}/users/{{user_id}}"
                        params = [{ name = "debug", value = "{{debug_level}}", disabled = true }]
                        headers = [{ name = "Authorization", value = "Bearer {{token}}" }]
                    "#}
                },
                "bar": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            variables = [{ name = "user_id", value = "1" }]
                        "#}
                    }
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/req1.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        let (url_editor, param_editor, header_editor) =
            request_editor.read_with(cx, |editor, cx| {
                let RequestEditorState::Ready(request) = &editor.request else {
                    panic!("expected request editor to be ready");
                };
                (
                    request.http.url_editor(cx),
                    request.http.params[0].value.clone(),
                    request.http.headers[0].value.clone(),
                )
            });
        let mut url_cx = EditorTestContext::for_editor_in(url_editor, cx);
        let mut param_cx = EditorTestContext::for_editor_in(param_editor, cx);
        let mut header_cx = EditorTestContext::for_editor_in(header_editor, cx);
        url_cx.assert_variable_highlights(
            "«{{server_url}}»/users/«{{user_id}}»",
            [
                HighlightKey::VariableUndefined,
                HighlightKey::VariableUndefined,
            ],
        );
        param_cx.assert_variable_highlights("«{{debug_level}}»", [HighlightKey::VariableDefined]);
        header_cx
            .assert_variable_highlights("Bearer «{{token}}»", [HighlightKey::VariableUndefined]);

        let buffer = request_editor.read_with(cx, |editor, _| editor.buffer.clone());
        temp_fs
            .write(
                &project_path.join(path!("foo/req1.toml")),
                indoc! {br#"
                    [meta]
                    version = 1

                    [http]
                    method = "GET"
                    url = "{{base_url}}/users/{{user_id}}"
                    params = [{ name = "debug", value = "{{debug_level}}", disabled = true }]
                    headers = [{ name = "Authorization", value = "Bearer {{token}}" }]
                "#},
            )
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;
        buffer
            .condition::<RequestBufferEvent>(cx, |buffer, _| {
                matches!(
                    buffer.request_file(),
                    RequestFileState::Parsed(request_file)
                        if request_file.http.url == "{{base_url}}/users/{{user_id}}"
                )
            })
            .await;

        let (url_editor, header_editor) = request_editor.read_with(cx, |editor, cx| {
            let RequestEditorState::Ready(request) = &editor.request else {
                panic!("expected request editor to be ready");
            };
            (
                request.http.url_editor(cx),
                request.http.headers[0].value.clone(),
            )
        });
        let mut url_cx = EditorTestContext::for_editor_in(url_editor, cx);
        let mut header_cx = EditorTestContext::for_editor_in(header_editor, cx);
        url_cx.assert_variable_highlights(
            "«{{base_url}}»/users/«{{user_id}}»",
            [
                HighlightKey::VariableDefined,
                HighlightKey::VariableUndefined,
            ],
        );

        let entry_id = project
            .read_with(cx, |project, cx| {
                project
                    .entry_for_path(&(worktree_id, rel_path("foo/req1.toml")).into(), cx)
                    .map(|entry| entry.id)
            })
            .unwrap();
        project
            .update(cx, |project, cx| {
                project.rename_entry(
                    entry_id,
                    (worktree_id, rel_path("bar/req1.toml")).into(),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        url_cx.assert_variable_highlights(
            "«{{base_url}}»/users/«{{user_id}}»",
            [HighlightKey::VariableDefined, HighlightKey::VariableDefined],
        );

        project.update(cx, |project, cx| {
            project
                .project_config_store()
                .clone()
                .update(cx, |project_config_store, cx| {
                    project_config_store.activate_environment(Some("Dev".to_string()), cx);
                });
        });

        header_cx.assert_variable_highlights("Bearer «{{token}}»", [HighlightKey::VariableDefined]);

        header_cx.update_editor(|editor, window, cx| {
            editor.set_text("Bearer {{api_key}}", window, cx);
        });

        header_cx
            .assert_variable_highlights("Bearer «{{api_key}}»", [HighlightKey::VariableUndefined]);
    }

    #[gpui::test]
    async fn test_variable_hover_in_request_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [
                          { name = "host", value = "api.zaku.dev" },
                          { name = "base_url", value = "https://{{host}}" },
                          { name = "query", value = "" }
                        ]
                    "#}
                },
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            variables = [{ name = "user_id", value = "1" }]
                        "#}
                    },
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "{{base_url}}/users/{{user_id}}"
                        params = [{ name = "q", value = "{{query}}" }]
                        headers = [{ name = "Authorization", value = "Bearer {{token}}" }]
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/req1.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        let (url_editor, param_editor, header_editor) =
            request_editor.read_with(cx, |editor, cx| {
                let RequestEditorState::Ready(request) = &editor.request else {
                    panic!("expected request editor to be ready");
                };
                (
                    request.http.url_editor(cx),
                    request.http.params[0].value.clone(),
                    request.http.headers[0].value.clone(),
                )
            });

        editor::test::trigger_hover(&url_editor, 4, cx);
        cx.run_until_parked();
        url_editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.hover_state.info_popovers[0].hover.variable,
                Some((
                    VariableScope::Project,
                    SharedString::from("https://api.zaku.dev")
                ))
            );
        });

        editor::test::trigger_hover(&url_editor, 23, cx);
        cx.run_until_parked();
        url_editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.hover_state.info_popovers[0].hover.variable,
                Some((
                    VariableScope::Folder(rel_path("foo").into()),
                    SharedString::from("1")
                ))
            );
        });

        editor::test::trigger_hover(&url_editor, 14, cx);
        cx.run_until_parked();
        url_editor.read_with(cx, |editor, _| {
            assert!(editor.hover_state.info_popovers.is_empty());
        });

        editor::test::trigger_hover(&param_editor, 4, cx);
        cx.run_until_parked();
        param_editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.hover_state.info_popovers[0].hover.variable,
                Some((VariableScope::Project, SharedString::from("")))
            );
        });

        editor::test::trigger_hover(&header_editor, 11, cx);
        cx.run_until_parked();
        header_editor.read_with(cx, |editor, _| {
            assert_eq!(editor.hover_state.info_popovers[0].hover.variable, None);
        });
    }

    #[gpui::test]
    async fn test_variable_completions_in_request_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "project.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [request]
                        variables = [
                          { name = "host", value = "api.zaku.dev" },
                          { name = "base_url", value = "https://{{host}}" }
                        ]
                    "#},
                    "environments": {
                        "Dev.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [environment]
                            variables = [{ name = "token", value = "test-token" }]
                        "#}
                    }
                },
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            variables = [{ name = "user_id", value = "1" }]
                        "#}
                    },
                    "req1.toml": indoc! {r#"
                        [meta]
                        version = 1

                        [http]
                        method = "GET"
                        url = "{{base_url}}/users/{{user_id}}"
                    "#}
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, _, cx) = build_workspace(&project, cx);

        project.update(cx, |project, cx| {
            project
                .project_config_store()
                .clone()
                .update(cx, |project_config_store, cx| {
                    project_config_store.activate_environment(Some("Dev".to_string()), cx);
                });
        });

        let request_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/req1.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<RequestEditor>()
            .unwrap();

        let url_editor = request_editor.read_with(cx, |editor, cx| {
            let RequestEditorState::Ready(request) = &editor.request else {
                panic!("expected request editor to be ready");
            };
            request.http.url_editor(cx)
        });
        let mut url_cx = EditorTestContext::for_editor_in(url_editor, cx);

        url_cx.update_editor(|editor, window, cx| {
            editor.set_text("", window, cx);
        });
        url_cx.simulate_input("{{");
        url_cx.assert_state("{{ˇ");
        url_cx.update_editor(|editor, _, _| {
            assert_eq!(
                completion_menu_entries(editor),
                &[
                    ["base_url", "https://api.zaku.dev", "Project"],
                    ["host", "api.zaku.dev", "Project"],
                    ["token", "test-token", "Environment"],
                    ["user_id", "1", "Folder"],
                ]
            );
        });

        url_cx.simulate_input("{");
        url_cx.assert_state("{{{ˇ");
        url_cx.update_editor(|editor, _, _| {
            assert!(!editor.has_visible_completions_menu());
        });

        url_cx.update_editor(|editor, window, cx| {
            editor.set_text("", window, cx);
        });
        url_cx.simulate_input("{{ba");
        url_cx.assert_state("{{baˇ");
        url_cx.update_editor(|editor, _, _| {
            assert_eq!(
                completion_menu_entries(editor),
                &[["base_url", "https://api.zaku.dev", "Project"]]
            );
        });
        url_cx.dispatch_action(actions::editor::ConfirmCompletion::default());
        url_cx.assert_state("{{base_url}}ˇ");
        url_cx.update_editor(|editor, _, _| {
            assert!(!editor.has_visible_completions_menu());
        });

        url_cx.update_editor(|editor, window, cx| {
            editor.set_text("{{}}", window, cx);
        });
        url_cx.set_selections_state("{{ˇ}}");
        url_cx.simulate_input("ba");
        url_cx.assert_state("{{baˇ}}");
        url_cx.update_editor(|editor, _, _| {
            assert_eq!(
                completion_menu_entries(editor),
                &[["base_url", "https://api.zaku.dev", "Project"]]
            );
        });
        url_cx.dispatch_action(actions::editor::ConfirmCompletion::default());
        url_cx.assert_state("{{base_urlˇ}}");
        url_cx.update_editor(|editor, _, _| {
            assert!(!editor.has_visible_completions_menu());
        });

        url_cx.update_editor(|editor, window, cx| {
            editor.set_text("{{base_url}}", window, cx);
        });
        url_cx.set_selections_state("{{baˇse_url}}");
        url_cx.dispatch_action(actions::editor::Delete);
        url_cx.assert_state("{{baˇe_url}}");
        url_cx.update_editor(|editor, _, _| {
            assert_eq!(
                completion_menu_entries(editor),
                &[["base_url", "https://api.zaku.dev", "Project"]]
            );
        });
        url_cx.dispatch_action(actions::editor::ConfirmCompletion::default());
        url_cx.assert_state("{{base_urlˇ}}");
        url_cx.update_editor(|editor, _, _| {
            assert!(!editor.has_visible_completions_menu());
        });

        url_cx.update_editor(|editor, window, cx| {
            editor.set_text("{{base_url}}", window, cx);
        });
        url_cx.dispatch_action(actions::editor::Backspace);
        url_cx.assert_state("{{base_url}ˇ");
        url_cx.update_editor(|editor, _, _| {
            assert!(!editor.has_visible_completions_menu());
        });

        url_cx.dispatch_action(actions::editor::Backspace);
        url_cx.assert_state("{{base_urlˇ");
        url_cx.update_editor(|editor, _, _| {
            assert_eq!(
                completion_menu_entries(editor),
                &[["base_url", "https://api.zaku.dev", "Project"]]
            );
        });

        for _ in 0..8 {
            url_cx.dispatch_action(actions::editor::Backspace);
        }
        url_cx.assert_state("{{ˇ");
        url_cx.update_editor(|editor, _, _| {
            assert_eq!(
                completion_menu_entries(editor),
                &[
                    ["base_url", "https://api.zaku.dev", "Project"],
                    ["host", "api.zaku.dev", "Project"],
                    ["token", "test-token", "Environment"],
                    ["user_id", "1", "Folder"],
                ]
            );
        });

        url_cx.dispatch_action(actions::editor::Backspace);
        url_cx.assert_state("{ˇ");
        url_cx.update_editor(|editor, _, _| {
            assert!(!editor.has_visible_completions_menu());
        });
    }
}
