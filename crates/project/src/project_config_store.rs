use gpui::{App, Context, Entity, EventEmitter, Subscription, Task};
use std::sync::Arc;

use collections::{BTreeMap, HashMap};
use fs::Fs;
use path::{PathStyle, RelPath};
use util::ResultExt;
use worktree::{
    ConfigFileKind, ConfigFileType, Entry, EnvironmentColor, EnvironmentFile, FolderFile,
    PathChange, ProjectFile, RequestAuth, RequestSetting, UpdatedEntriesSet, Variable, Worktree,
    WorktreeId,
};

use crate::{
    ProjectPath,
    buffer_store::is_not_found_error,
    worktree_store::{WorktreeStore, WorktreeStoreEvent},
};

pub enum ProjectConfigStoreEvent {
    ConfigFileUpdated(Result<Arc<RelPath>, InvalidConfigFileError>),
    ActiveEnvironmentChanged,
    ConfigFilesLoaded,
}

#[derive(Debug, Clone)]
pub struct InvalidConfigFileError {
    pub path: Arc<RelPath>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableScope {
    Project,
    Environment {
        name: String,
        color: Option<EnvironmentColor>,
    },
    Folder(Arc<RelPath>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestScope {
    Project,
    Folder(Arc<RelPath>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSetting<T> {
    pub value: T,
    pub scope: Option<RequestScope>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRequestSettings {
    pub send_cookies: ResolvedSetting<bool>,
    pub store_cookies: ResolvedSetting<bool>,
}

impl Default for ResolvedRequestSettings {
    fn default() -> Self {
        Self {
            send_cookies: ResolvedSetting {
                value: true,
                scope: None,
            },
            store_cookies: ResolvedSetting {
                value: true,
                scope: None,
            },
        }
    }
}

impl ResolvedRequestSettings {
    pub fn resolved_setting(&self, setting: RequestSetting) -> &ResolvedSetting<bool> {
        match setting {
            RequestSetting::SendCookies => &self.send_cookies,
            RequestSetting::StoreCookies => &self.store_cookies,
        }
    }
}

pub struct ProjectConfigStore {
    worktree_store: Entity<WorktreeStore>,
    fs: Arc<dyn Fs>,
    root_worktree_id: Option<WorktreeId>,
    project_file: Option<ProjectFile>,
    environment_files: BTreeMap<String, EnvironmentFile>,
    folder_files: BTreeMap<Arc<RelPath>, FolderFile>,
    active_environment: Option<String>,
    loading_files: HashMap<Arc<RelPath>, Task<()>>,
    initial_load_completed: bool,
    _worktree_store_subscription: Subscription,
}

impl ProjectConfigStore {
    pub fn new(
        worktree_store: &Entity<WorktreeStore>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) -> Self {
        let worktree_store_subscription =
            cx.subscribe(worktree_store, |this, worktree_store, event, cx| {
                this.on_worktree_store_event(&worktree_store, event, cx);
            });

        Self {
            worktree_store: worktree_store.clone(),
            fs,
            root_worktree_id: None,
            project_file: None,
            environment_files: BTreeMap::default(),
            folder_files: BTreeMap::default(),
            active_environment: None,
            loading_files: HashMap::default(),
            initial_load_completed: true,
            _worktree_store_subscription: worktree_store_subscription,
        }
    }

    pub fn initial_load_completed(&self) -> bool {
        self.initial_load_completed
    }

    pub fn project_file(&self) -> Option<&ProjectFile> {
        self.project_file.as_ref()
    }

    pub fn environments(&self) -> impl Iterator<Item = (&str, &EnvironmentFile)> {
        self.environment_files
            .iter()
            .map(|(name, environment_file)| (name.as_str(), environment_file))
    }

    pub fn environment_file(&self, name: &str) -> Option<&EnvironmentFile> {
        self.environment_files.get(name)
    }

    pub fn folder_file(&self, folder: &RelPath) -> Option<&FolderFile> {
        self.folder_files.get(folder)
    }

    pub fn active_environment(&self) -> Option<&str> {
        self.active_environment.as_deref()
    }

    pub fn activate_environment(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        if self.active_environment != name {
            self.active_environment = name;
            cx.emit(ProjectConfigStoreEvent::ActiveEnvironmentChanged);
        }
    }

    pub fn environment_entries<'a>(&self, cx: &'a App) -> impl Iterator<Item = &'a Entry> {
        self.worktree_store
            .read(cx)
            .root_worktree(cx)
            .into_iter()
            .flat_map(move |worktree| {
                worktree
                    .read(cx)
                    .child_entries(path::project_environments_folder_relative_path())
            })
            .filter(|entry| {
                ConfigFileType::for_path(&entry.path) == Some(ConfigFileType::Environment)
            })
    }

    pub fn active_environment_entry<'a>(&self, cx: &'a App) -> Option<&'a Entry> {
        let name = self.active_environment.as_deref()?;
        self.environment_entries(cx)
            .find(|entry| entry.path.file_stem() == Some(name))
    }

    pub fn is_active_environment_missing(&self, cx: &App) -> bool {
        self.initial_load_completed()
            && self.active_environment.is_some()
            && self.active_environment_entry(cx).is_none()
    }

    pub fn variables_for_request(&self, request_path: &ProjectPath) -> HashMap<String, String> {
        self.scoped_variables_for_request(request_path)
            .into_iter()
            .map(|(_, variable)| (variable.name.clone(), variable.value.clone()))
            .collect()
    }

    pub fn scoped_variables_for_request(
        &self,
        request_path: &ProjectPath,
    ) -> Vec<(VariableScope, &Variable)> {
        if self.root_worktree_id != Some(request_path.worktree_id) {
            return Vec::new();
        }

        let folder_files = request_path
            .path
            .ancestors()
            .skip(1)
            .filter_map(|folder| self.folder_files.get_key_value(folder))
            .collect::<Vec<_>>();

        // Later scopes override earlier ones.
        self.project_file
            .iter()
            .flat_map(|project_file| {
                project_file
                    .request
                    .variables
                    .iter()
                    .map(|variable| (VariableScope::Project, variable))
            })
            .chain(
                self.active_environment
                    .as_deref()
                    .and_then(|name| self.environment_files.get_key_value(name))
                    .into_iter()
                    .flat_map(|(name, environment_file)| {
                        environment_file
                            .environment
                            .variables
                            .iter()
                            .map(move |variable| {
                                let scope = VariableScope::Environment {
                                    name: name.clone(),
                                    color: environment_file.environment.color,
                                };
                                (scope, variable)
                            })
                    }),
            )
            .chain(
                folder_files
                    .into_iter()
                    .rev()
                    .flat_map(|(folder, folder_file)| {
                        folder_file
                            .request
                            .variables
                            .iter()
                            .map(move |variable| (VariableScope::Folder(folder.clone()), variable))
                    }),
            )
            .filter(|(_, variable)| !variable.disabled)
            .collect()
    }

    pub fn inherited_auth_for_path(
        &self,
        project_path: &ProjectPath,
    ) -> Option<(RequestScope, &RequestAuth)> {
        if self.root_worktree_id != Some(project_path.worktree_id) {
            return None;
        }

        project_path
            .path
            .ancestors()
            .skip(1)
            .find_map(|folder| {
                let (folder, folder_file) = self.folder_files.get_key_value(folder)?;
                let auth = folder_file.request.auth.as_ref()?;
                Some((RequestScope::Folder(folder.clone()), auth))
            })
            .or_else(|| {
                let auth = self
                    .project_file
                    .as_ref()?
                    .request
                    .auth
                    .as_ref()
                    .filter(|auth| !matches!(auth, RequestAuth::None))?;
                Some((RequestScope::Project, auth))
            })
    }

    pub fn inherited_settings_for_path(
        &self,
        project_path: &ProjectPath,
    ) -> ResolvedRequestSettings {
        let mut resolved_settings = ResolvedRequestSettings::default();
        if self.root_worktree_id != Some(project_path.worktree_id) {
            return resolved_settings;
        }

        let folder_settings = project_path.path.ancestors().skip(1).filter_map(|folder| {
            let (folder, folder_file) = self.folder_files.get_key_value(folder)?;
            Some((
                RequestScope::Folder(folder.clone()),
                folder_file.request.settings.as_ref()?,
            ))
        });
        let project_settings = self
            .project_file
            .as_ref()
            .and_then(|project_file| project_file.request.settings.as_ref())
            .map(|settings| (RequestScope::Project, settings));
        for (scope, settings) in folder_settings.chain(project_settings) {
            if resolved_settings.send_cookies.scope.is_none()
                && let Some(value) = settings.send_cookies
            {
                resolved_settings.send_cookies = ResolvedSetting {
                    value,
                    scope: Some(scope.clone()),
                };
            }
            if resolved_settings.store_cookies.scope.is_none()
                && let Some(value) = settings.store_cookies
            {
                resolved_settings.store_cookies = ResolvedSetting {
                    value,
                    scope: Some(scope.clone()),
                };
            }
        }
        resolved_settings
    }

    fn on_worktree_store_event(
        &mut self,
        worktree_store: &Entity<WorktreeStore>,
        event: &WorktreeStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorktreeStoreEvent::WorktreeUpdatedEntries(worktree_id, changes) => {
                if let Some(root_worktree) = worktree_store.read(cx).root_worktree(cx)
                    && root_worktree.read(cx).id() == *worktree_id
                {
                    self.root_worktree_id = Some(*worktree_id);
                    self.update_config_files(&root_worktree, changes, cx);
                }
            }
            WorktreeStoreEvent::WorktreeAdded(worktree) => {
                if worktree.read(cx).is_visible() {
                    self.initial_load_completed = false;
                    let initial_scan = worktree_store.read(cx).wait_for_initial_scan();
                    cx.spawn(async move |this, cx| {
                        initial_scan.await;
                        if let Err(error) = this.update(cx, |this, cx| {
                            this.update_initial_load_state(cx);
                        }) {
                            log::trace!(
                                "Failed to update project config store after initial scan: {error:?}"
                            );
                        }
                    })
                    .detach();
                }
            }
            WorktreeStoreEvent::WorktreeRemoved(worktree_id) => {
                if self.root_worktree_id == Some(*worktree_id) {
                    self.root_worktree_id = None;
                    self.project_file = None;
                    self.environment_files.clear();
                    self.folder_files.clear();
                    self.loading_files.clear();
                    self.update_initial_load_state(cx);
                }
            }
            WorktreeStoreEvent::WorktreeUpdatedGitRepositories(_, _)
            | WorktreeStoreEvent::WorktreeDeletedEntry(_, _) => {}
        }
    }

    fn update_config_files(
        &mut self,
        worktree: &Entity<Worktree>,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        for (path, entry_id, change) in changes.iter() {
            let Some(kind) = ConfigFileKind::for_path(path) else {
                continue;
            };

            if change == &PathChange::Removed {
                self.loading_files.remove(path);
                // Renamed files keep their entry id; follow it now instead of reporting the active
                // environment missing.
                if let ConfigFileKind::Environment(name) = &kind
                    && let Some(ConfigFileKind::Environment(new_name)) = worktree
                        .read(cx)
                        .entry_for_id(*entry_id)
                        .and_then(|entry| ConfigFileKind::for_path(&entry.path))
                {
                    if let Some(environment_file) = self.environment_files.remove(name) {
                        self.environment_files
                            .insert(new_name.clone(), environment_file);
                    }
                    if self.active_environment.as_ref() == Some(name) {
                        self.activate_environment(Some(new_name), cx);
                    }
                    cx.emit(ProjectConfigStoreEvent::ConfigFileUpdated(Ok(path.clone())));
                } else {
                    self.update_config_file(path.clone(), kind, None, cx);
                }
                continue;
            }

            let fs = self.fs.clone();
            let abs_path = worktree.read(cx).absolutize(path);
            let loading_task = cx.spawn({
                let path = path.clone();
                async move |this, cx| {
                    let contents = match fs.load(&abs_path).await {
                        Ok(contents) => Some(contents),
                        Err(error) if is_not_found_error(&error) => None,
                        Err(error) => Err(error).log_err(),
                    };

                    this.update(cx, |this, cx| {
                        this.loading_files.remove(&path);
                        this.update_config_file(path, kind, contents.as_deref(), cx);
                    })
                    .log_err();
                }
            });
            self.loading_files.insert(path.clone(), loading_task);
        }
    }

    fn update_config_file(
        &mut self,
        path: Arc<RelPath>,
        kind: ConfigFileKind,
        contents: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let config_file_kind = match &kind {
            ConfigFileKind::Project => "project",
            ConfigFileKind::Environment(_) => "environment",
            ConfigFileKind::Folder(_) => "folder",
        };
        let update_result = match (kind, contents) {
            (ConfigFileKind::Project, Some(contents)) => {
                worktree::parse_config_file(contents).map(|project_file| {
                    self.project_file = Some(project_file);
                })
            }
            (ConfigFileKind::Project, None) => {
                self.project_file = None;
                Ok(())
            }
            (ConfigFileKind::Environment(name), Some(contents)) => {
                worktree::parse_config_file(contents).map(|environment_file| {
                    self.environment_files.insert(name, environment_file);
                })
            }
            (ConfigFileKind::Environment(name), None) => {
                self.environment_files.remove(&name);
                Ok(())
            }
            (ConfigFileKind::Folder(folder), Some(contents)) => {
                worktree::parse_config_file(contents).map(|folder_file| {
                    self.folder_files.insert(folder, folder_file);
                })
            }
            (ConfigFileKind::Folder(folder), None) => {
                self.folder_files.remove(&folder);
                Ok(())
            }
        };
        let result = match update_result {
            Ok(()) => Ok(path),
            Err(error) => {
                let message = format!(
                    "Failed to parse {config_file_kind} config file {}:\n{error}",
                    path.display(PathStyle::local())
                );
                log::error!("{message}");
                Err(InvalidConfigFileError { path, message })
            }
        };
        cx.emit(ProjectConfigStoreEvent::ConfigFileUpdated(result));
        self.update_initial_load_state(cx);
    }

    fn update_initial_load_state(&mut self, cx: &mut Context<Self>) {
        if !self.initial_load_completed()
            && self.loading_files.is_empty()
            && self.worktree_store.read(cx).initial_scan_completed()
        {
            self.initial_load_completed = true;
            cx.emit(ProjectConfigStoreEvent::ConfigFilesLoaded);
        }
    }
}

impl EventEmitter<ProjectConfigStoreEvent> for ProjectConfigStore {}
