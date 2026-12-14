mod items;
mod persistence;

use gpui::{
    Anchor, AnyElement, App, Context, Div, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Hsla, ScrollHandle, SharedString, Subscription, TextStyleRefinement, Window,
    prelude::*,
};
use std::{collections::HashMap, iter, rc::Rc};
use strum::IntoEnumIterator;

use actions::project_config_editor::{OpenSettingsAt, ProjectConfigEditorTab};
use editor::{Editor, EditorEvent, EditorMode, VariableProvider, VariableProviderDelegate};
use path::{PathStyle, RelPath};
use project::{
    ConfigFile, ConfigFileKind, ConfigFileState, ConfigFileType, EnvironmentColor, Project,
    ProjectConfigBuffer, ProjectConfigBufferEvent, ProjectPath, RequestAuth, RequestAuthType,
    RequestSetting, RequestSettings, Variable,
    project_config_store::{
        ProjectConfigStoreEvent, RequestScope, ResolvedRequestSettings, VariableScope,
    },
};
use theme::GlobalTheme;
use ui::{
    ActiveTheme, Button, ButtonCommon, ButtonSize, ButtonVariant, Checkbox, Clickable, Color,
    ContextMenu, DropdownMenu, DropdownVariant, DynamicSpacing, FixedWidth, Icon, IconAsset,
    IconButton, IconButtonShape, IconPosition, IconSize, Indicator, LineHeightStyle, Link,
    ScrollAxes, Scrollbars, StyledTypography, Text, TextCommon, TextSize, ToggleState, Tooltip,
    TrackLayout, WithScrollbar,
};
use util::ResultExt;
use workspace::Workspace;

pub fn init(cx: &mut App) {
    workspace::register_project_item::<ProjectConfigEditor>(cx);
    workspace::register_serializable_item::<ProjectConfigEditor>(cx);

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, action: &OpenSettingsAt, window, cx| {
            let Some(worktree) = workspace.project().read(cx).root_worktree(cx) else {
                return;
            };
            let path = match &action.folder {
                Some(folder) => {
                    let Some(folder) = RelPath::from_unix_str(folder).log_err() else {
                        return;
                    };
                    folder.join(path::project_folder_file_relative_path())
                }
                None => path::project_config_file_relative_path().into_arc(),
            };
            let project_path = ProjectPath {
                worktree_id: worktree.read(cx).id(),
                path,
            };
            let tab = action.tab;
            let open_task = workspace.open_path(project_path, None, true, window, cx);
            cx.spawn_in(window, async move |_, cx| {
                let item = open_task.await?;
                if let Some(project_config_editor) = item.downcast::<ProjectConfigEditor>() {
                    project_config_editor.update(cx, |project_config_editor, cx| {
                        project_config_editor.active_tab = tab;
                        cx.notify();
                    });
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        });
    })
    .detach();
}

struct VariableRow {
    name: Entity<Editor>,
    value: Entity<Editor>,
    disabled: bool,
    _input_subscriptions: Vec<Subscription>,
}

impl VariableRow {
    fn variable(&self, cx: &App) -> Variable {
        Variable {
            name: self.name.read(cx).text(cx),
            value: self.value.read(cx).text(cx),
            disabled: self.disabled,
        }
    }

    fn set_disabled(&mut self, disabled: bool, cx: &mut App) {
        self.disabled = disabled;
        for editor in [&self.name, &self.value] {
            editor.update(cx, |editor, cx| {
                editor.set_muted(disabled);
                cx.notify();
            });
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

struct AuthFields {
    auth_type: Option<RequestAuthType>,
    basic_auth: BasicAuth,
    bearer_auth: BearerAuth,
    _input_subscriptions: Vec<Subscription>,
}

impl AuthFields {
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

    fn editors(&self) -> [Entity<Editor>; 4] {
        [
            self.basic_auth.username.clone(),
            self.basic_auth.password.clone(),
            self.bearer_auth.token.clone(),
            self.bearer_auth.prefix.clone(),
        ]
    }
}

fn new_input(
    mode: EditorMode,
    placeholder: Option<&str>,
    text: Option<&str>,
    masked: bool,
    variable_provider: &Rc<VariableProvider<ProjectConfigEditorVariableDelegate>>,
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

#[derive(Debug, PartialEq)]
enum ValidationState {
    None,
    Warning(String),
    Error(String),
}

fn is_empty_variable(variable: &Variable) -> bool {
    variable.name.trim().is_empty() && variable.value.trim().is_empty()
}

fn is_valid_variable_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
        && characters.all(project::is_variable_name_char)
}

fn validation_states(variables: &[Variable]) -> Vec<ValidationState> {
    let mut enabled_name_counts = HashMap::<&str, usize>::new();
    for variable in variables.iter().filter(|variable| !variable.disabled) {
        *enabled_name_counts
            .entry(variable.name.as_str())
            .or_default() += 1;
    }

    variables
        .iter()
        .map(|variable| {
            if is_empty_variable(variable) {
                ValidationState::None
            } else if variable.name.trim().is_empty() {
                ValidationState::Error("Variable name must be provided.".to_string())
            } else if !is_valid_variable_name(&variable.name) {
                ValidationState::Error(
                    "Variable name must start with a letter and contain only letters, digits, '_', '-' and '.'."
                        .to_string(),
                )
            } else if !variable.disabled
                && enabled_name_counts
                    .get(variable.name.as_str())
                    .is_some_and(|count| *count > 1)
            {
                ValidationState::Warning(format!(
                    "Variable '{}' is defined more than once; the last one is used.",
                    variable.name
                ))
            } else {
                ValidationState::None
            }
        })
        .collect()
}

fn variables_from_rows(rows: &[VariableRow], cx: &App) -> Vec<Variable> {
    rows.iter()
        .map(|row| row.variable(cx))
        .filter(|variable| !is_empty_variable(variable))
        .collect()
}

fn input_box(
    editor: &Entity<Editor>,
    disabled: bool,
    validation_color: Option<Hsla>,
    cx: &mut App,
) -> Div {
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
        .border_color(validation_color.unwrap_or(if disabled {
            theme_colors.border_disabled
        } else {
            theme_colors.border_variant
        }))
        .bg(theme_colors.editor_background)
        .track_focus(&focus_handle)
        .focus(|this| {
            this.border_color(validation_color.unwrap_or(if disabled {
                theme_colors.border_disabled
            } else {
                theme_colors.border_focused
            }))
        })
        .child(editor.clone())
}

fn scoped_variables(
    project: &Entity<Project>,
    buffer: &Entity<ProjectConfigBuffer>,
    cx: &App,
) -> Option<Vec<(VariableScope, Variable)>> {
    let project_config_store = project.read(cx).project_config_store().read(cx);
    // Config files are still loading, so color nothing and show no completions.
    if !project_config_store.initial_load_completed() {
        return None;
    }

    let buffer = buffer.read(cx);
    let ConfigFileState::Parsed(config_file) = buffer.config_file() else {
        return None;
    };
    let project_variables = project_config_store.project_file().map(|project_file| {
        (
            VariableScope::Project,
            project_file.request.variables.as_slice(),
        )
    });
    let active_environment_variables = project_config_store.active_environment().and_then(|name| {
        let environment_file = project_config_store.environment_file(name)?;
        Some((
            VariableScope::Environment {
                name: name.to_string(),
                color: environment_file.environment.color,
            },
            environment_file.environment.variables.as_slice(),
        ))
    });
    let scope_variables = match buffer.file_type() {
        ConfigFileType::Project => vec![
            Some((VariableScope::Project, config_file.variables())),
            active_environment_variables,
        ],
        ConfigFileType::Environment => vec![
            project_variables,
            Some((
                VariableScope::Environment {
                    name: buffer
                        .file()
                        .path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string(),
                    color: match config_file {
                        ConfigFile::Environment(environment_file) => {
                            environment_file.environment.color
                        }
                        ConfigFile::Project(_) | ConfigFile::Folder(_) => None,
                    },
                },
                config_file.variables(),
            )),
        ],
        ConfigFileType::Folder => {
            let Some(ConfigFileKind::Folder(folder)) =
                ConfigFileKind::for_path(&buffer.file().path)
            else {
                return None;
            };
            let parent_folders = folder.ancestors().skip(1).collect::<Vec<_>>();
            [project_variables, active_environment_variables]
                .into_iter()
                .chain(parent_folders.into_iter().rev().map(|parent_folder| {
                    let folder_file = project_config_store.folder_file(parent_folder)?;
                    Some((
                        VariableScope::Folder(parent_folder.into()),
                        folder_file.request.variables.as_slice(),
                    ))
                }))
                .chain([Some((
                    VariableScope::Folder(folder.clone()),
                    config_file.variables(),
                ))])
                .collect()
        }
    };
    Some(
        scope_variables
            .into_iter()
            .flatten()
            .flat_map(|(scope, variables)| {
                variables
                    .iter()
                    .map(move |variable| (scope.clone(), variable))
            })
            .filter(|(_, variable)| !variable.disabled)
            .map(|(scope, variable)| (scope, variable.clone()))
            .collect(),
    )
}

struct ProjectConfigEditorVariableDelegate {
    project: Entity<Project>,
    buffer: Entity<ProjectConfigBuffer>,
}

impl VariableProviderDelegate for ProjectConfigEditorVariableDelegate {
    fn variables(&self, cx: &App) -> Option<Vec<(VariableScope, Variable)>> {
        self::scoped_variables(&self.project, &self.buffer, cx)
    }
}

pub enum ProjectConfigEditorEvent {
    ProjectConfigBufferEdited,
    DirtyChanged,
    Saved,
    TitleChanged,
    FileHandleChanged,
}

enum ProjectConfigEditorState {
    Ready {
        rows: Vec<VariableRow>,
        auth_fields: Option<AuthFields>,
        settings: Option<RequestSettings>,
    },
    Invalid {
        error: String,
    },
}

pub struct ProjectConfigEditor {
    focus_handle: FocusHandle,
    project: Entity<Project>,
    buffer: Entity<ProjectConfigBuffer>,
    variable_provider: Rc<VariableProvider<ProjectConfigEditorVariableDelegate>>,
    state: ProjectConfigEditorState,
    active_tab: ProjectConfigEditorTab,
    saved_variables: Option<Vec<Variable>>,
    saved_auth: Option<RequestAuth>,
    saved_settings: RequestSettings,
    variables_scroll_handle: ScrollHandle,
    auth_scroll_handle: ScrollHandle,
    settings_scroll_handle: ScrollHandle,
    _buffer_subscription: Subscription,
    _project_config_store_subscription: Subscription,
    _theme_subscription: Subscription,
}

impl ProjectConfigEditor {
    fn for_buffer(
        project: Entity<Project>,
        buffer: Entity<ProjectConfigBuffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let variable_provider =
            Rc::new(VariableProvider::new(ProjectConfigEditorVariableDelegate {
                project: project.clone(),
                buffer: buffer.clone(),
            }));
        let config_file = buffer.read(cx).config_file().clone();
        let (state, saved_variables, saved_auth, saved_settings) =
            Self::state_from_config_file(config_file, &variable_provider, window, cx);
        let buffer_subscription = cx.subscribe_in(
            &buffer,
            window,
            |project_config_editor, buffer, event: &ProjectConfigBufferEvent, window, cx| {
                match event {
                    ProjectConfigBufferEvent::DirtyChanged => {
                        cx.emit(ProjectConfigEditorEvent::DirtyChanged);
                        cx.notify();
                    }
                    ProjectConfigBufferEvent::FileHandleChanged => {
                        cx.emit(ProjectConfigEditorEvent::TitleChanged);
                        cx.emit(ProjectConfigEditorEvent::FileHandleChanged);
                        cx.notify();
                    }
                    ProjectConfigBufferEvent::Saved => {
                        cx.emit(ProjectConfigEditorEvent::Saved);
                        cx.notify();
                    }
                    ProjectConfigBufferEvent::Reloaded => {
                        let config_file = buffer.read(cx).config_file().clone();
                        let (state, saved_variables, saved_auth, saved_settings) =
                            Self::state_from_config_file(
                                config_file,
                                &project_config_editor.variable_provider,
                                window,
                                cx,
                            );
                        project_config_editor.state = state;
                        project_config_editor.saved_variables = saved_variables;
                        project_config_editor.saved_auth = saved_auth;
                        project_config_editor.saved_settings = saved_settings;
                        project_config_editor.update_variable_highlights(cx);
                        cx.emit(ProjectConfigEditorEvent::TitleChanged);
                        cx.notify();
                    }
                    ProjectConfigBufferEvent::ReloadNeeded => {}
                }
            },
        );
        let project_config_store = project.read(cx).project_config_store().clone();
        let project_config_store_subscription = cx.subscribe(
            &project_config_store,
            |project_config_editor, _, event: &ProjectConfigStoreEvent, cx| match event {
                ProjectConfigStoreEvent::ConfigFileUpdated(_)
                | ProjectConfigStoreEvent::ConfigFilesLoaded
                | ProjectConfigStoreEvent::ActiveEnvironmentChanged => {
                    project_config_editor.update_variable_highlights(cx);
                    cx.notify();
                }
            },
        );
        let theme_subscription =
            cx.observe_global_in::<GlobalTheme>(window, |project_config_editor, _, cx| {
                project_config_editor.update_variable_highlights(cx);
            });

        let this = Self {
            focus_handle: cx.focus_handle(),
            project,
            buffer,
            variable_provider,
            state,
            active_tab: ProjectConfigEditorTab::Variables,
            saved_variables,
            saved_auth,
            saved_settings,
            variables_scroll_handle: ScrollHandle::new(),
            auth_scroll_handle: ScrollHandle::new(),
            settings_scroll_handle: ScrollHandle::new(),
            _buffer_subscription: buffer_subscription,
            _project_config_store_subscription: project_config_store_subscription,
            _theme_subscription: theme_subscription,
        };
        this.update_variable_highlights(cx);
        this
    }

    fn state_from_config_file(
        config_file: ConfigFileState,
        variable_provider: &Rc<VariableProvider<ProjectConfigEditorVariableDelegate>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        ProjectConfigEditorState,
        Option<Vec<Variable>>,
        Option<RequestAuth>,
        RequestSettings,
    ) {
        match config_file {
            ConfigFileState::Parsed(config_file) => {
                let variables = config_file.variables();
                let rows = variables
                    .iter()
                    .map(|variable| {
                        Self::new_variable_row(Some(variable), variable_provider, window, cx)
                    })
                    .collect();
                let saved_variables = variables
                    .iter()
                    .filter(|variable| !is_empty_variable(variable))
                    .cloned()
                    .collect();
                let auth_fields = match &config_file {
                    ConfigFile::Project(_) => Some(Self::new_auth_fields(
                        config_file
                            .auth()
                            .filter(|auth| !matches!(auth, RequestAuth::None)),
                        variable_provider,
                        window,
                        cx,
                    )),
                    ConfigFile::Folder(_) => Some(Self::new_auth_fields(
                        config_file.auth(),
                        variable_provider,
                        window,
                        cx,
                    )),
                    ConfigFile::Environment(_) => None,
                };
                let saved_auth = auth_fields
                    .as_ref()
                    .and_then(|auth_fields| auth_fields.auth(cx));
                let settings = match &config_file {
                    ConfigFile::Project(_) | ConfigFile::Folder(_) => {
                        Some(config_file.settings().copied().unwrap_or_default())
                    }
                    ConfigFile::Environment(_) => None,
                };
                (
                    ProjectConfigEditorState::Ready {
                        rows,
                        auth_fields,
                        settings,
                    },
                    Some(saved_variables),
                    saved_auth,
                    settings.unwrap_or_default(),
                )
            }
            ConfigFileState::Invalid(error) => (
                ProjectConfigEditorState::Invalid { error },
                None,
                None,
                RequestSettings::default(),
            ),
        }
    }

    fn new_variable_row(
        variable: Option<&Variable>,
        variable_provider: &Rc<VariableProvider<ProjectConfigEditorVariableDelegate>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> VariableRow {
        let name = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Name", cx);
            if let Some(variable) = variable {
                editor.set_text(&variable.name, window, cx);
            }
            editor
        });
        let value = self::new_input(
            EditorMode::AutoHeight {
                min_lines: 1,
                max_lines: Some(4),
            },
            Some("Value"),
            variable.map(|variable| variable.value.as_str()),
            false,
            variable_provider,
            window,
            cx,
        );
        let input_subscriptions = [&name, &value]
            .into_iter()
            .map(|editor| {
                cx.subscribe_in(
                    editor,
                    window,
                    |project_config_editor, _, event: &EditorEvent, _, cx| {
                        if *event == EditorEvent::BufferEdited {
                            project_config_editor.mark_edited(cx);
                        }
                    },
                )
            })
            .collect();

        let mut row = VariableRow {
            name,
            value,
            disabled: false,
            _input_subscriptions: input_subscriptions,
        };
        if let Some(variable) = variable {
            row.set_disabled(variable.disabled, cx);
        }
        row
    }

    fn new_auth_fields(
        auth: Option<&RequestAuth>,
        variable_provider: &Rc<VariableProvider<ProjectConfigEditorVariableDelegate>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AuthFields {
        let (username, password) = match auth {
            Some(RequestAuth::Basic { username, password }) => {
                (username.as_str(), password.as_str())
            }
            Some(RequestAuth::None | RequestAuth::Bearer { .. }) | None => ("", ""),
        };
        let (token, prefix) = match auth {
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
        let input_subscriptions = [
            &basic_auth.username,
            &basic_auth.password,
            &bearer_auth.token,
            &bearer_auth.prefix,
        ]
        .into_iter()
        .map(|editor| {
            cx.subscribe_in(
                editor,
                window,
                |project_config_editor, _, event: &EditorEvent, _, cx| {
                    if *event == EditorEvent::BufferEdited {
                        project_config_editor.mark_edited(cx);
                    }
                },
            )
        })
        .collect();

        AuthFields {
            auth_type: auth.map(RequestAuth::auth_type),
            basic_auth,
            bearer_auth,
            _input_subscriptions: input_subscriptions,
        }
    }

    fn mark_edited(&mut self, cx: &mut Context<Self>) {
        let ProjectConfigEditorState::Ready {
            rows,
            auth_fields,
            settings,
        } = &self.state
        else {
            return;
        };

        let variables = self::variables_from_rows(rows, cx);
        let auth = auth_fields.as_ref().map(|auth_fields| auth_fields.auth(cx));
        let settings = *settings;
        let is_dirty = self
            .saved_variables
            .as_ref()
            .is_some_and(|saved_variables| *saved_variables != variables)
            || auth.as_ref().is_some_and(|auth| *auth != self.saved_auth)
            || settings.is_some_and(|settings| settings != self.saved_settings);
        let dirty_changed = self.buffer.update(cx, |buffer, cx| {
            if let ConfigFileState::Parsed(config_file) = buffer.config_file() {
                let mut config_file = config_file.clone();
                config_file.set_variables(variables);
                if let Some(auth) = auth {
                    config_file.set_auth(auth);
                }
                if let Some(settings) = settings {
                    config_file
                        .set_settings((settings != RequestSettings::default()).then_some(settings));
                }
                buffer.set_config_file(ConfigFileState::Parsed(config_file), cx);
            }
            buffer.set_dirty(is_dirty, cx)
        });

        cx.emit(ProjectConfigEditorEvent::ProjectConfigBufferEdited);
        if dirty_changed {
            cx.emit(ProjectConfigEditorEvent::DirtyChanged);
        }
        self.update_variable_highlights(cx);
        cx.notify();
    }

    fn update_variable_highlights(&self, cx: &mut Context<Self>) {
        let ProjectConfigEditorState::Ready {
            rows, auth_fields, ..
        } = &self.state
        else {
            return;
        };

        let variables = self::scoped_variables(&self.project, &self.buffer, cx);
        for editor in rows
            .iter()
            .map(|row| row.value.clone())
            .chain(auth_fields.iter().flat_map(AuthFields::editors))
        {
            editor.update(cx, |editor, cx| {
                editor.highlight_variables(variables.as_deref(), cx);
            });
        }
    }

    fn toggle_auth_masked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ProjectConfigEditorState::Ready {
            auth_fields: Some(auth_fields),
            ..
        } = &mut self.state
        else {
            return;
        };
        let (editor, masked) = match auth_fields.auth_type {
            Some(RequestAuthType::Basic) => (
                &auth_fields.basic_auth.password,
                &mut auth_fields.basic_auth.password_masked,
            ),
            Some(RequestAuthType::Bearer) => (
                &auth_fields.bearer_auth.token,
                &mut auth_fields.bearer_auth.token_masked,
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
        if let ProjectConfigEditorState::Ready {
            auth_fields: Some(auth_fields),
            ..
        } = &mut self.state
            && auth_fields.auth_type != auth_type
        {
            auth_fields.auth_type = auth_type;
            self.mark_edited(cx);
        }
    }

    fn set_request_setting(
        &mut self,
        setting: RequestSetting,
        value: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if let ProjectConfigEditorState::Ready {
            settings: Some(settings),
            ..
        } = &mut self.state
            && setting.value(settings) != value
        {
            setting.set_value(settings, value);
            self.mark_edited(cx);
        }
    }

    fn inherited_folder_settings(&self, cx: &App) -> ResolvedRequestSettings {
        let Some(project_path) = self.project_path(cx) else {
            return ResolvedRequestSettings::default();
        };
        let Some(ConfigFileKind::Folder(folder)) = ConfigFileKind::for_path(&project_path.path)
        else {
            return ResolvedRequestSettings::default();
        };
        self.project
            .read(cx)
            .project_config_store()
            .read(cx)
            .inherited_settings_for_path(&ProjectPath {
                worktree_id: project_path.worktree_id,
                path: folder,
            })
    }

    fn project_path(&self, cx: &App) -> Option<ProjectPath> {
        project::ProjectItem::project_path(self.buffer.read(cx), cx)
    }

    fn path_style(&self, cx: &App) -> PathStyle {
        self.project.read(cx).path_style(cx)
    }

    fn title(&self, cx: &App) -> SharedString {
        let buffer = self.buffer.read(cx);
        match buffer.file_type() {
            ConfigFileType::Project => SharedString::from("Project Settings"),
            ConfigFileType::Environment => buffer
                .file()
                .path
                .file_stem()
                .map_or_default(|name| SharedString::from(name.to_owned())),
            ConfigFileType::Folder => self.path_for_folder(0, true, cx).unwrap_or_default(),
        }
    }

    fn path_for_folder(
        &self,
        height: usize,
        include_folder_name: bool,
        cx: &App,
    ) -> Option<SharedString> {
        let Some(ConfigFileKind::Folder(folder)) =
            ConfigFileKind::for_path(&self.buffer.read(cx).file().path)
        else {
            return None;
        };
        let path_style = self.path_style(cx);
        let height = height.saturating_add(1);
        let mut components = folder.components().collect::<Vec<_>>();
        let start = components.len().saturating_sub(height);
        let mut components = components.split_off(start);

        if !include_folder_name {
            components.pop()?;
        }

        if components.is_empty() {
            return None;
        }

        Some(SharedString::from(
            components.join(path_style.primary_separator()),
        ))
    }

    fn environment_color(&self, cx: &App) -> Option<EnvironmentColor> {
        match self.buffer.read(cx).config_file() {
            ConfigFileState::Parsed(ConfigFile::Environment(environment_file)) => {
                environment_file.environment.color
            }
            ConfigFileState::Parsed(ConfigFile::Project(_) | ConfigFile::Folder(_))
            | ConfigFileState::Invalid(_) => None,
        }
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
                Text::new(match self.buffer.read(cx).file_type() {
                    ConfigFileType::Project => "Invalid Project Settings",
                    ConfigFileType::Environment => "Invalid Environment",
                    ConfigFileType::Folder => "Invalid Folder Settings",
                })
                .size(TextSize::Large)
                .color(Color::Error),
            )
            .child(Text::new(error.to_string()).color(Color::Muted))
    }

    fn render_variables(
        &self,
        rows: &[VariableRow],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let variables = rows.iter().map(|row| row.variable(cx)).collect::<Vec<_>>();
        let rows = rows
            .iter()
            .zip(self::validation_states(&variables))
            .enumerate()
            .map(|(index, (row, validation_state))| {
                let validation_color_and_message = match validation_state {
                    ValidationState::None => None,
                    ValidationState::Error(message) => Some((Color::Error.color(cx), message)),
                    ValidationState::Warning(message) => Some((Color::Warning.color(cx), message)),
                };
                let checkbox = ui::checkbox(
                    ("variable-checkbox", index),
                    ToggleState::from(!row.disabled),
                )
                .on_click(cx.listener(
                    move |project_config_editor, new_state: &ToggleState, _, cx| {
                        let disabled = !new_state.selected();
                        if let ProjectConfigEditorState::Ready { rows, .. } =
                            &mut project_config_editor.state
                            && let Some(row) = rows.get_mut(index)
                            && row.disabled != disabled
                        {
                            row.set_disabled(disabled, cx);
                            project_config_editor.mark_edited(cx);
                        }
                    },
                ));
                let theme_colors = cx.theme().colors();
                let remove_button = IconButton::new(("variable-remove", index), IconAsset::Close)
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
                    .on_click(cx.listener(move |project_config_editor, _, _, cx| {
                        let ProjectConfigEditorState::Ready { rows, .. } =
                            &mut project_config_editor.state
                        else {
                            return;
                        };
                        if index >= rows.len() {
                            return;
                        }
                        rows.remove(index);
                        project_config_editor.mark_edited(cx);
                    }));
                let name_input = self::input_box(
                    &row.name,
                    row.disabled,
                    validation_color_and_message
                        .as_ref()
                        .map(|(color, _)| *color),
                    cx,
                )
                .items_center();

                gpui::div()
                    .id(("variable-row", index))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .child(
                        gpui::div()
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
                                    .child(name_input)
                                    .child(self::input_box(&row.value, row.disabled, None, cx))
                                    .child(gpui::div().flex().items_center().child(remove_button)),
                            ),
                    )
                    .when_some(validation_color_and_message, |this, (color, message)| {
                        this.child(
                            gpui::div().ml(Checkbox::container_size()).pl_1p5().child(
                                Text::new(message)
                                    .color(Color::from(color))
                                    .size(TextSize::Small),
                            ),
                        )
                    })
            })
            .collect::<Vec<_>>();
        let add_button = Button::new("variable-add", "Add Variable")
            .start_icon(
                Icon::new(IconAsset::Plus)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .variant(ButtonVariant::OutlinedGhost)
            .size(ButtonSize::Medium)
            .on_click(cx.listener(|project_config_editor, _, window, cx| {
                let row = Self::new_variable_row(
                    None,
                    &project_config_editor.variable_provider,
                    window,
                    cx,
                );
                if let ProjectConfigEditorState::Ready { rows, .. } =
                    &mut project_config_editor.state
                {
                    rows.push(row);
                }
                project_config_editor.mark_edited(cx);
            }));
        let theme_colors = cx.theme().colors();

        gpui::div()
            .flex()
            .flex_col()
            .w_full()
            .flex_1()
            .min_h_0()
            .child(
                gpui::div()
                    .id("variables")
                    .flex()
                    .flex_col()
                    .track_scroll(&self.variables_scroll_handle)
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
                    .id("variables-scrollbar")
                    .tracked_scroll_handle(&self.variables_scroll_handle)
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

    fn render_tab_bar(
        &self,
        rows: &[VariableRow],
        auth_fields: &AuthFields,
        settings: &RequestSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active_tab = self.active_tab;
        let auth_type_dropdown = (active_tab == ProjectConfigEditorTab::Authorization).then(|| {
            let is_folder = self.buffer.read(cx).file_type() == ConfigFileType::Folder;
            let auth_type = auth_fields.auth_type;
            let none_label = if is_folder { "Inherit" } else { "None" };
            let label = auth_type.map_or(none_label, |auth_type| auth_type.display_name());
            let project_config_editor = cx.weak_entity();

            let context_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                for type_option in iter::chain(
                    [None],
                    RequestAuthType::iter()
                        .filter(|auth_type| is_folder || *auth_type != RequestAuthType::None)
                        .map(Some),
                ) {
                    let project_config_editor = project_config_editor.clone();
                    let display_name =
                        type_option.map_or(none_label, |auth_type| auth_type.display_name());
                    menu = menu.toggleable_entry(
                        display_name,
                        type_option == auth_type,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            if let Err(error) =
                                project_config_editor.update(cx, |project_config_editor, cx| {
                                    project_config_editor.set_auth_type(type_option, cx);
                                })
                            {
                                log::debug!("Failed to update auth type: {error:?}");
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
        let theme_colors = cx.theme().colors();
        let has_auth = matches!(
            auth_fields.auth_type,
            Some(RequestAuthType::Basic | RequestAuthType::Bearer)
        );

        let render_tab =
            |id: ElementId, active: bool, title: SharedString, tab: ProjectConfigEditorTab| {
                let theme_colors = cx.theme().colors();
                let text_color = if active {
                    Color::Custom(theme_colors.panel_tab_active_foreground)
                } else {
                    Color::Custom(theme_colors.panel_tab_inactive_foreground)
                };
                let count = match tab {
                    ProjectConfigEditorTab::Variables => rows
                        .iter()
                        .filter(|row| !row.disabled && !is_empty_variable(&row.variable(cx)))
                        .count(),
                    ProjectConfigEditorTab::Authorization => 0,
                    ProjectConfigEditorTab::Settings => RequestSetting::iter()
                        .filter(|setting| setting.value(settings).is_some())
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
                    .on_click(cx.listener(move |project_config_editor, _, _, cx| {
                        cx.stop_propagation();
                        if project_config_editor.active_tab != tab {
                            project_config_editor.active_tab = tab;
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
                                tab == ProjectConfigEditorTab::Authorization && has_auth,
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
            .id("project-config-editor-tabs")
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(DynamicSpacing::Base36.px(cx))
            .pl_1()
            .pr_2()
            .border_b_1()
            .border_color(theme_colors.border)
            .bg(theme_colors.panel_tab_bar_background)
            .child(render_tab(
                ElementId::Name("variables-tab".into()),
                active_tab == ProjectConfigEditorTab::Variables,
                "Variables".into(),
                ProjectConfigEditorTab::Variables,
            ))
            .child(render_tab(
                ElementId::Name("authorization-tab".into()),
                active_tab == ProjectConfigEditorTab::Authorization,
                "Authorization".into(),
                ProjectConfigEditorTab::Authorization,
            ))
            .child(render_tab(
                ElementId::Name("settings-tab".into()),
                active_tab == ProjectConfigEditorTab::Settings,
                "Settings".into(),
                ProjectConfigEditorTab::Settings,
            ))
            .when_some(auth_type_dropdown, |this, auth_type_dropdown| {
                this.child(gpui::div().flex_1().min_w_0())
                    .child(gpui::div().flex_none().child(auth_type_dropdown))
            })
            .into_any_element()
    }

    fn render_auth(
        &self,
        auth_fields: &AuthFields,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fields = match auth_fields.auth_type {
            Some(RequestAuthType::Basic) => Some([
                ("Username", &auth_fields.basic_auth.username, None),
                (
                    "Password",
                    &auth_fields.basic_auth.password,
                    Some(("password-mask", auth_fields.basic_auth.password_masked)),
                ),
            ]),
            Some(RequestAuthType::Bearer) => Some([
                (
                    "Token",
                    &auth_fields.bearer_auth.token,
                    Some(("token-mask", auth_fields.bearer_auth.token_masked)),
                ),
                ("Prefix", &auth_fields.bearer_auth.prefix, None),
            ]),
            Some(RequestAuthType::None) | None => None,
        };
        let auth = if let Some(fields) = fields {
            gpui::div()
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
                            let input = self::input_box(editor, false, None, cx).when_some(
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
                                                    |project_config_editor, _, window, cx| {
                                                        project_config_editor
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
            let (message, source) = if auth_fields.auth_type.is_some()
                || self.buffer.read(cx).file_type() != ConfigFileType::Folder
            {
                ("No authorization".to_string(), None)
            } else {
                let inherited_auth = self.project_path(cx).and_then(|project_path| {
                    let Some(ConfigFileKind::Folder(folder)) =
                        ConfigFileKind::for_path(&project_path.path)
                    else {
                        return None;
                    };
                    self.project
                        .read(cx)
                        .project_config_store()
                        .read(cx)
                        .inherited_auth_for_path(&ProjectPath {
                            worktree_id: project_path.worktree_id,
                            path: folder,
                        })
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
        settings: &RequestSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let scrollbar_track_background = cx.theme().colors().scrollbar_track_background;
        let is_folder = self.buffer.read(cx).file_type() == ConfigFileType::Folder;
        let inherited_settings = self.inherited_folder_settings(cx);

        gpui::div()
            .flex()
            .flex_col()
            .w_full()
            .flex_1()
            .min_h_0()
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
                                let value = setting.value(settings);
                                let inherited = inherited_settings.resolved_setting(setting);
                                let checked = value.unwrap_or(inherited.value);
                                let inherited_value = inherited.value;
                                let is_inherited =
                                    is_folder && value.is_none() && inherited.scope.is_some();
                                let source = match (is_folder, value, &inherited.scope) {
                                    (true, Some(_), _) => Some(
                                        IconButton::new(reset_id, IconAsset::Undo)
                                            .shape(IconButtonShape::Square)
                                            .icon_color(Color::Muted)
                                            .size(ButtonSize::None)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text("Reset"))
                                            .on_click(cx.listener(
                                                move |project_config_editor, _, _, cx| {
                                                    project_config_editor
                                                        .set_request_setting(setting, None, cx);
                                                },
                                            ))
                                            .into_any_element(),
                                    ),
                                    (true, None, Some(scope)) => {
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
                                    (true, None, None) | (false, _, _) => None,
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
                                                move |project_config_editor,
                                                      toggle_state: &ToggleState,
                                                      _,
                                                      cx| {
                                                    let selected = toggle_state.selected();
                                                    let value = if is_folder {
                                                        Some(selected)
                                                    } else {
                                                        (selected != inherited_value)
                                                            .then_some(selected)
                                                    };
                                                    project_config_editor
                                                        .set_request_setting(setting, value, cx);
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

    fn render_config_file(
        &self,
        rows: &[VariableRow],
        auth_fields: Option<&AuthFields>,
        settings: Option<&RequestSettings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab_bar = auth_fields.zip(settings).map(|(auth_fields, settings)| {
            self.render_tab_bar(rows, auth_fields, settings, window, cx)
        });
        let content = match (auth_fields, settings, self.active_tab) {
            (Some(auth_fields), _, ProjectConfigEditorTab::Authorization) => {
                self.render_auth(auth_fields, window, cx)
            }
            (_, Some(settings), ProjectConfigEditorTab::Settings) => {
                self.render_settings(settings, window, cx)
            }
            (_, _, ProjectConfigEditorTab::Variables)
            | (None, _, ProjectConfigEditorTab::Authorization)
            | (_, None, ProjectConfigEditorTab::Settings) => {
                self.render_variables(rows, window, cx)
            }
        };
        let theme_colors = cx.theme().colors();

        gpui::div()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .w_full()
            .flex_1()
            .min_h_0()
            .bg(theme_colors.panel_background)
            .children(tab_bar)
            .child(content)
    }
}

impl EventEmitter<ProjectConfigEditorEvent> for ProjectConfigEditor {}

impl Focusable for ProjectConfigEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ProjectConfigEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.state {
            ProjectConfigEditorState::Ready {
                rows,
                auth_fields,
                settings,
            } => self.render_config_file(rows, auth_fields.as_ref(), settings.as_ref(), window, cx),
            ProjectConfigEditorState::Invalid { error } => self.render_invalid(error, cx),
        }
        .key_context("ProjectConfigEditor")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use gpui::{Modifiers, TestAppContext};
    use indoc::indoc;
    use serde_json::json;
    use std::sync::Arc;

    use editor::{display_map::HighlightKey, test::editor_test_context::EditorTestContext};
    use fs::{Fs, TempFs};
    use path::rel_path;
    use settings::SettingsStore;
    use theme::LoadThemes;
    use util_macros::path;
    use workspace::{AppState, Item, build_workspace, pane::PaneEvent};
    use worktree::WorktreeModelHandle;

    fn init_test(app_state: Arc<AppState>, cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test_new(cx);
            cx.set_global(settings_store);
            theme::init(LoadThemes::JustBase, cx);
            workspace::init(app_state, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    #[gpui::test]
    async fn test_save_from_project_config_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "environments": {
                        "Dev.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [environment]
                            color = "green"
                            variables = [
                              { name = "base_url", value = "http://localhost:8000" },
                              { name = "user_id", value = "1" },
                              { name = "timeout", value = "30" },
                              { name = "debug", value = "1" }
                            ]
                        "#}
                    }
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let (workspace, cx) = build_workspace(&project, cx);

        let project_config_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/environments/Dev.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        let add_button_bounds = cx.debug_bounds("BUTTON-variable-add").unwrap();
        cx.simulate_click(add_button_bounds.center(), Modifiers::default());

        project_config_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });

        project_config_editor.update_in(cx, |editor, window, cx| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            let row = rows.first().unwrap();
            row.value.update(cx, |editor, cx| {
                editor.set_text("http://localhost:3000", window, cx);
            });
            let row = &rows[1];
            row.name.update(cx, |editor, cx| {
                editor.set_text("account_id", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-variable-checkbox-2").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        let remove_button_bounds = cx.debug_bounds("ICON_BUTTON-variable-remove-3").unwrap();
        cx.simulate_click(remove_button_bounds.center(), Modifiers::default());

        project_config_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        project_config_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/environments/Dev.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [environment]
                color = "green"
                variables = [
                  { name = "base_url", value = "http://localhost:3000" },
                  { name = "account_id", value = "1" },
                  { name = "timeout", value = "30", disabled = true }
                ]
            "#}
        );
    }

    #[gpui::test]
    async fn test_save_creates_config_files(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                "foo": {},
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let (workspace, cx) = build_workspace(&project, cx);

        let project_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/project.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        project_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });

        let add_button_bounds = cx.debug_bounds("BUTTON-variable-add").unwrap();
        cx.simulate_click(add_button_bounds.center(), Modifiers::default());
        project_editor.update_in(cx, |editor, window, cx| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            let row = rows.first().unwrap();
            row.name.update(cx, |editor, cx| {
                editor.set_text("base_url", window, cx);
            });
            row.value.update(cx, |editor, cx| {
                editor.set_text("https://api.zaku.dev", window, cx);
            });
        });

        project_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        project_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/project.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                variables = [{ name = "base_url", value = "https://api.zaku.dev" }]
            "#}
        );

        let foo_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/.zaku/folder.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        foo_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });

        let add_button_bounds = cx.debug_bounds("BUTTON-variable-add").unwrap();
        cx.simulate_click(add_button_bounds.center(), Modifiers::default());
        foo_editor.update_in(cx, |editor, window, cx| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            let row = rows.first().unwrap();
            row.name.update(cx, |editor, cx| {
                editor.set_text("user_id", window, cx);
            });
            row.value.update(cx, |editor, cx| {
                editor.set_text("1", window, cx);
            });
        });

        foo_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        foo_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/foo/.zaku/folder.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                variables = [{ name = "user_id", value = "1" }]
            "#}
        );
    }

    #[gpui::test]
    async fn test_save_auth_from_project_config_editor(cx: &mut TestAppContext) {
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
                        auth = { type = "none" }
                        variables = [{ name = "token", value = "test-token" }]
                    "#},
                },
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            auth = { type = "basic", username = "{{username}}", password = "{{password}}" }
                            variables = [{ name = "user_id", value = "1" }]
                        "#},
                    },
                },
                "req1.toml": "",
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        cx.run_until_parked();
        let (workspace, cx) = build_workspace(&project, cx);

        let project_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/project.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        project_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        project.read_with(cx, |project, cx| {
            assert_eq!(
                project
                    .project_config_store()
                    .read(cx)
                    .inherited_auth_for_path(&ProjectPath {
                        worktree_id,
                        path: Arc::from(rel_path("req1.toml")),
                    }),
                None
            );
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        project_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/project.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                variables = [{ name = "token", value = "test-token" }]
            "#}
        );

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
        project_editor.update_in(cx, |editor, window, cx| {
            let ProjectConfigEditorState::Ready {
                auth_fields: Some(auth_fields),
                ..
            } = &editor.state
            else {
                panic!("expected project config editor to be ready");
            };
            auth_fields.bearer_auth.token.update(cx, |editor, cx| {
                editor.set_text("{{token}}", window, cx);
            });
        });

        project_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        project_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/project.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                auth = { type = "bearer", token = "{{token}}" }
                variables = [{ name = "token", value = "test-token" }]
            "#}
        );

        let foo_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/.zaku/folder.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        foo_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });

        let tab_bounds = cx.debug_bounds("TAB-authorization-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let button_bounds = cx.debug_bounds("BUTTON-auth-type").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        // Popover menus defer focus until the second frame.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        let menu_item_bounds = cx.debug_bounds("MENU_ITEM-Inherit").unwrap();
        cx.simulate_click(menu_item_bounds.center(), Modifiers::default());

        foo_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        foo_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/foo/.zaku/folder.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                variables = [{ name = "user_id", value = "1" }]
            "#}
        );
    }

    #[gpui::test]
    async fn test_save_settings_from_project_config_editor(cx: &mut TestAppContext) {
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
                        auth = { type = "bearer", token = "{{token}}" }
                        variables = [{ name = "token", value = "test-token" }]
                    "#},
                },
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            settings = { store_cookies = false }
                            variables = [{ name = "user_id", value = "1" }]
                        "#},
                    },
                },
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        cx.run_until_parked();
        let (workspace, cx) = build_workspace(&project, cx);

        let project_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/project.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        let tab_bounds = cx.debug_bounds("TAB-settings-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-send-cookies").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());

        project_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        project_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/project.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                auth = { type = "bearer", token = "{{token}}" }
                settings = { send_cookies = false }
                variables = [{ name = "token", value = "test-token" }]
            "#}
        );

        let checkbox_bounds = cx.debug_bounds("CHECKBOX-send-cookies").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        project_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/project.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                auth = { type = "bearer", token = "{{token}}" }
                variables = [{ name = "token", value = "test-token" }]
            "#}
        );

        let foo_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/.zaku/folder.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        let tab_bounds = cx.debug_bounds("TAB-settings-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let button_bounds = cx.debug_bounds("ICON_BUTTON-store-cookies-reset").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());

        foo_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        foo_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/foo/.zaku/folder.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [request]
                variables = [{ name = "user_id", value = "1" }]
            "#}
        );
    }

    #[gpui::test]
    async fn test_open_inherited_source_from_folder_settings(cx: &mut TestAppContext) {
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
                        auth = { type = "bearer", token = "{{token}}" }
                        settings = { send_cookies = false }
                        variables = [{ name = "token", value = "test-token" }]
                    "#},
                },
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            variables = [{ name = "user_id", value = "1" }]
                        "#},
                    },
                },
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        cx.run_until_parked();
        let (workspace, cx) = build_workspace(&project, cx);
        let pane = workspace.update_in(cx, |workspace, _, _| workspace.pane().clone());

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/.zaku/folder.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        let tab_bounds = cx.debug_bounds("TAB-authorization-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let link_bounds = cx.debug_bounds("LINK-project").unwrap();
        cx.simulate_click(link_bounds.center(), Modifiers::default());
        pane.condition::<PaneEvent>(cx, |pane, cx| {
            pane.active_item()
                .and_then(|item| item.project_path(cx))
                .is_some_and(|project_path| {
                    project_path.path.as_ref() == rel_path(".zaku/project.toml")
                })
        })
        .await;
        cx.run_until_parked();

        let project_editor = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_item_as::<ProjectConfigEditor>(cx).unwrap()
        });
        project_editor.read_with(cx, |editor, cx| {
            assert_eq!(
                editor.project_path(cx),
                Some((worktree_id, rel_path(".zaku/project.toml")).into())
            );
            assert!(editor.active_tab == ProjectConfigEditorTab::Authorization);
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/.zaku/folder.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        let tab_bounds = cx.debug_bounds("TAB-settings-tab").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        let link_bounds = cx.debug_bounds("LINK-project").unwrap();
        cx.simulate_click(link_bounds.center(), Modifiers::default());
        pane.condition::<PaneEvent>(cx, |pane, cx| {
            pane.active_item()
                .and_then(|item| item.project_path(cx))
                .is_some_and(|project_path| {
                    project_path.path.as_ref() == rel_path(".zaku/project.toml")
                })
        })
        .await;
        cx.run_until_parked();

        project_editor.read_with(cx, |editor, cx| {
            assert_eq!(
                editor.project_path(cx),
                Some((worktree_id, rel_path(".zaku/project.toml")).into())
            );
            assert!(editor.active_tab == ProjectConfigEditorTab::Settings);
        });
    }

    #[gpui::test]
    async fn test_save_conflicting_project_config_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "environments": {
                        "Dev.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [environment]
                            color = "green"
                            variables = [{ name = "base_url", value = "http://localhost:8000" }]
                        "#}
                    }
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let (workspace, cx) = build_workspace(&project, cx);

        let project_config_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/environments/Dev.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        project_config_editor.update_in(cx, |editor, window, cx| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            let row = rows.first().unwrap();
            row.value.update(cx, |editor, cx| {
                editor.set_text("http://localhost:4321", window, cx);
            });
        });

        temp_fs
            .write(
                &project_path.join(path!(".zaku/environments/Dev.toml")),
                indoc! {br#"
                    [meta]
                    version = 1

                    [environment]
                    color = "green"
                    variables = [{ name = "base_url", value = "http://localhost:3000" }]
                "#},
            )
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;

        project_config_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
            assert!(editor.has_conflict(cx));
        });

        let save_task = workspace.update_in(cx, |workspace, window, cx| {
            workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Overwrite");
        save_task.await.unwrap();

        project_config_editor.read_with(cx, |editor, cx| {
            assert!(!editor.is_dirty(cx));
            assert!(!editor.has_conflict(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/environments/Dev.toml".as_ref())
                .await
                .unwrap(),
            indoc! {r#"
                [meta]
                version = 1

                [environment]
                color = "green"
                variables = [{ name = "base_url", value = "http://localhost:4321" }]
            "#}
        );
    }

    #[gpui::test]
    async fn test_save_invalid_variable_name(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let dev_env = indoc! {r#"
            [meta]
            version = 1

            [environment]
            color = "green"
            variables = [{ name = "base_url", value = "http://localhost:8000" }]
        "#};
        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "environments": {
                        "Dev.toml": dev_env
                    }
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        let (workspace, cx) = build_workspace(&project, cx);

        let project_config_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/environments/Dev.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        project_config_editor.update_in(cx, |editor, window, cx| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            let row = rows.first().unwrap();
            row.name.update(cx, |editor, cx| {
                editor.set_text("1st", window, cx);
            });
        });

        let error = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(actions::pane::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), "Cannot save invalid variable names");
        project_config_editor.read_with(cx, |editor, cx| {
            assert!(editor.is_dirty(cx));
        });
        assert_eq!(
            temp_fs
                .load("project/.zaku/environments/Dev.toml".as_ref())
                .await
                .unwrap(),
            dev_env
        );
    }

    #[test]
    fn test_is_valid_variable_name() {
        assert!(is_valid_variable_name("base_url"));
        assert!(is_valid_variable_name("api.v2"));
        assert!(is_valid_variable_name("user-id"));

        assert!(!is_valid_variable_name("1st"));
        assert!(!is_valid_variable_name("_token"));
        assert!(!is_valid_variable_name("base url"));
    }

    #[test]
    fn test_validation_states() {
        let variables = [
            ("", "", false),
            ("  ", "1", false),
            ("1st", "1", false),
            ("page_size", "20", false),
            ("page_size", "50", false),
            ("timeout", "30", false),
            ("timeout", "60", true),
        ]
        .into_iter()
        .map(|(name, value, disabled)| Variable {
            name: name.to_string(),
            value: value.to_string(),
            disabled,
        })
        .collect::<Vec<_>>();

        assert_eq!(
            validation_states(&variables),
            vec![
                ValidationState::None,
                ValidationState::Error("Variable name must be provided.".to_string()),
                ValidationState::Error(
                    "Variable name must start with a letter and contain only letters, digits, '_', '-' and '.'."
                        .to_string(),
                ),
                ValidationState::Warning(
                    "Variable 'page_size' is defined more than once; the last one is used."
                        .to_string(),
                ),
                ValidationState::Warning(
                    "Variable 'page_size' is defined more than once; the last one is used."
                        .to_string(),
                ),
                ValidationState::None,
                ValidationState::None,
            ]
        );
    }

    #[gpui::test]
    async fn test_reload_invalid_environment(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));

        init_test(app_state, cx);

        temp_fs.insert_tree(
            path!("project"),
            json!({
                ".zaku": {
                    "environments": {
                        "Dev.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [environment]
                            color = "green"
                            variables = [{ name = "base_url", value = "http://localhost:8000" }]
                        "#}
                    }
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap());
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let (workspace, cx) = build_workspace(&project, cx);

        let project_config_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/environments/Dev.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        temp_fs
            .write(
                &project_path.join(path!(".zaku/environments/Dev.toml")),
                b"[environment",
            )
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;
        cx.run_until_parked();

        project_config_editor.read_with(cx, |editor, cx| {
            let ProjectConfigEditorState::Invalid { error } = &editor.state else {
                panic!("expected project config editor to be invalid");
            };
            assert_eq!(error, "unclosed table, expected `]` at line 1 column 13");
            assert!(!editor.can_save(cx));
        });

        temp_fs
            .write(
                &project_path.join(path!(".zaku/environments/Dev.toml")),
                indoc! {br#"
                    [meta]
                    version = 1

                    [environment]
                    color = "green"
                    variables = [
                      { name = "base_url", value = "http://localhost:3000" },
                      { name = "user_id", value = "1" }
                    ]
                "#},
            )
            .await
            .unwrap();
        worktree.flush_fs_events(cx).await;
        cx.run_until_parked();

        project_config_editor.read_with(cx, |editor, cx| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            assert_eq!(
                variables_from_rows(rows, cx),
                vec![
                    Variable {
                        name: "base_url".to_string(),
                        value: "http://localhost:3000".to_string(),
                        disabled: false,
                    },
                    Variable {
                        name: "user_id".to_string(),
                        value: "1".to_string(),
                        disabled: false,
                    },
                ]
            );
            assert!(editor.can_save(cx));
        });
    }

    #[gpui::test]
    async fn test_variable_highlights_in_project_config_editor(cx: &mut TestAppContext) {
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
                          { name = "query", value = "user:{{user_id}}" }
                        ]
                    "#},
                    "environments": {
                        "Dev.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [environment]
                            variables = [
                              { name = "host", value = "localhost:8000" },
                              { name = "base_url", value = "http://{{host}}" },
                              { name = "user_id", value = "{{base_url}}/{{version}}" },
                              { name = "timeout", value = "{{base_url}}/debug", disabled = true }
                            ]
                        "#}
                    }
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, cx) = build_workspace(&project, cx);

        let dev_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/environments/Dev.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        let (variable1_name_editor, variable2_editor, variable3_editor, variable4_editor) =
            dev_editor.read_with(cx, |editor, _| {
                let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                    panic!("expected project config editor to be ready");
                };
                (
                    rows[0].name.clone(),
                    rows[1].value.clone(),
                    rows[2].value.clone(),
                    rows[3].value.clone(),
                )
            });
        let mut variable2_cx = EditorTestContext::for_editor_in(variable2_editor, cx);
        let mut variable3_cx = EditorTestContext::for_editor_in(variable3_editor, cx);
        let mut variable4_cx = EditorTestContext::for_editor_in(variable4_editor, cx);
        variable2_cx
            .assert_variable_highlights("http://«{{host}}»", [HighlightKey::VariableDefined]);
        variable3_cx.assert_variable_highlights(
            "«{{base_url}}»/«{{version}}»",
            [
                HighlightKey::VariableDefined,
                HighlightKey::VariableUndefined,
            ],
        );
        variable4_cx
            .assert_variable_highlights("«{{base_url}}»/debug", [HighlightKey::VariableDefined]);

        variable1_name_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("hostname", window, cx);
        });

        variable2_cx
            .assert_variable_highlights("http://«{{host}}»", [HighlightKey::VariableUndefined]);

        let project_settings_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/project.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();

        let project_variable2_editor = project_settings_editor.read_with(cx, |editor, _| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            rows[1].value.clone()
        });
        let mut project_variable2_cx =
            EditorTestContext::for_editor_in(project_variable2_editor, cx);
        project_variable2_cx
            .assert_variable_highlights("user:«{{user_id}}»", [HighlightKey::VariableUndefined]);

        project.update(cx, |project, cx| {
            project
                .project_config_store()
                .clone()
                .update(cx, |project_config_store, cx| {
                    project_config_store.activate_environment(Some("Dev".to_string()), cx);
                });
        });

        project_variable2_cx
            .assert_variable_highlights("user:«{{user_id}}»", [HighlightKey::VariableDefined]);
    }

    #[gpui::test]
    async fn test_variable_precedence_in_project_config_editor(cx: &mut TestAppContext) {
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
                          { name = "channel", value = "stable" },
                          { name = "release", value = "{{channel}}/latest" }
                        ]
                    "#},
                    "environments": {
                        "Dev.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [environment]
                            color = "green"
                            variables = [
                              { name = "channel", value = "beta" },
                              { name = "release", value = "{{channel}}/latest" }
                            ]
                        "#}
                    }
                },
                "foo": {
                    ".zaku": {
                        "folder.toml": indoc! {r#"
                            [meta]
                            version = 1

                            [request]
                            variables = [
                              { name = "channel", value = "stable" },
                              { name = "target", value = "linux-x86_64" }
                            ]
                        "#}
                    },
                    "bar": {
                        ".zaku": {
                            "folder.toml": indoc! {r#"
                                [meta]
                                version = 1

                                [request]
                                variables = [
                                  { name = "target", value = "macos-aarch64" },
                                  { name = "release", value = "{{channel}}/latest/{{target}}" }
                                ]
                            "#}
                        }
                    }
                }
            }),
        );

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs.clone(), &project_path, cx).await;
        let worktree_id = cx.update(|cx| project.read(cx).root_worktree(cx).unwrap().read(cx).id());
        cx.run_until_parked();
        let (workspace, cx) = build_workspace(&project, cx);

        project.update(cx, |project, cx| {
            project
                .project_config_store()
                .clone()
                .update(cx, |project_config_store, cx| {
                    project_config_store.activate_environment(Some("Dev".to_string()), cx);
                });
        });

        let expected_variable = Some((
            VariableScope::Environment {
                name: "Dev".to_string(),
                color: Some(EnvironmentColor::Green),
            },
            SharedString::from("beta"),
        ));

        let project_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/project.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();
        let project_value_editor = project_editor.read_with(cx, |editor, _| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            rows[1].value.clone()
        });

        editor::test::trigger_hover(&project_value_editor, 4, cx);
        cx.run_until_parked();

        project_value_editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.hover_state.info_popovers[0].hover.variable,
                expected_variable
            );
        });

        let dev_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path(".zaku/environments/Dev.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();
        let dev_value_editor = dev_editor.read_with(cx, |editor, _| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            rows[1].value.clone()
        });

        editor::test::trigger_hover(&dev_value_editor, 4, cx);
        cx.run_until_parked();

        dev_value_editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.hover_state.info_popovers[0].hover.variable,
                expected_variable
            );
        });

        let bar_editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("foo/bar/.zaku/folder.toml")).into(),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<ProjectConfigEditor>()
            .unwrap();
        let bar_value_editor = bar_editor.read_with(cx, |editor, _| {
            let ProjectConfigEditorState::Ready { rows, .. } = &editor.state else {
                panic!("expected project config editor to be ready");
            };
            rows[1].value.clone()
        });

        editor::test::trigger_hover(&bar_value_editor, 4, cx);
        cx.run_until_parked();

        bar_value_editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.hover_state.info_popovers[0].hover.variable,
                Some((
                    VariableScope::Folder(rel_path("foo").into()),
                    SharedString::from("stable")
                ))
            );
        });

        editor::test::trigger_hover(&bar_value_editor, 21, cx);
        cx.run_until_parked();

        bar_value_editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.hover_state.info_popovers[0].hover.variable,
                Some((
                    VariableScope::Folder(rel_path("foo/bar").into()),
                    SharedString::from("macos-aarch64")
                ))
            );
        });
    }
}
