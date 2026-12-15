mod persistence;

use anyhow::{Context as _, anyhow};
use cookie::{ParseError, SameSite, time::OffsetDateTime};
use cookie_store::{Cookie, CookieDomain, CookieExpiration, RawCookie};
use gpui::{
    Anchor, AnyElement, App, Context, DismissEvent, Div, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, ListAlignment, ListState, Pixels, PromptLevel,
    ScrollHandle, SharedString, Subscription, Task, TextStyleRefinement, WeakEntity, Window,
    prelude::*,
};
use jiff::{Span, Timestamp, ZonedDateTime, civil::DateTime, tz::TimeZone};
use std::collections::HashMap;
use url::Url;

use editor::{Editor, EditorEvent};
use project::{Project, cookie_store::CookieStoreEvent};
use ui::{
    ActiveTheme, Banner, Button, ButtonCommon, ButtonLike, ButtonSize, ButtonVariant, Checkbox,
    Clickable, Color, ContextMenu, Disableable, Divider, DividerColor, DropdownMenu,
    DropdownVariant, FixedWidth, Headline, HeadlineSize, Icon, IconAsset, IconButton, IconPosition,
    IconSize, KeyBinding, ScrollAxes, Scrollbars, Severity, StyledExt, Text, TextCommon, TextSize,
    ToggleState, Tooltip, TrackLayout, WithScrollbar,
};
use workspace::{
    Item, ItemId, ModalView, SerializableItem, Workspace, WorkspaceId, delete_unloaded_items,
    pane::Pane, status_bar::StatusItemView,
};

use crate::persistence::CookiesEditorDb;

const MAX_COOKIE_NAME_LENGTH: usize = 40;
const MAX_COOKIE_PATH_LENGTH: usize = 40;

pub fn init(cx: &mut App) {
    workspace::register_serializable_item::<CookiesEditor>(cx);

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &actions::zaku::OpenCookies, window, cx| {
            open_cookies_editor(workspace, window, cx);
        });
    })
    .detach();
}

fn open_cookies_editor(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let pane = workspace.pane().clone();
    let existing_cookies_editor_index = pane
        .read(cx)
        .items()
        .position(|item| item.downcast::<CookiesEditor>().is_some());

    if let Some(index) = existing_cookies_editor_index {
        pane.update(cx, |pane, cx| {
            pane.activate_item(index, true, true, window, cx);
        });
        return;
    }

    let project = workspace.project().clone();
    let cookies_editor =
        cx.new(|cx| CookiesEditor::new(workspace.weak_handle(), project, window, cx));
    workspace.add_item_to_active_pane(Box::new(cookies_editor), None, true, window, cx);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CookieKey {
    domain: String,
    path: String,
    name: String,
}

impl CookieKey {
    fn for_cookie(cookie: &Cookie) -> Self {
        Self {
            domain: String::from(&cookie.domain),
            path: String::from(&cookie.path),
            name: cookie.name().to_string(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CookieEditMode {
    Fields,
    Raw,
}

#[derive(Clone, Default)]
struct CookieFields {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    expires: Option<Timestamp>,
    http_only: bool,
    secure: bool,
    same_site: Option<SameSite>,
}

impl CookieFields {
    fn for_cookie(cookie: &Cookie) -> Self {
        Self {
            name: cookie.name().to_string(),
            value: cookie.value().to_string(),
            domain: String::from(&cookie.domain),
            host_only: matches!(cookie.domain, CookieDomain::HostOnly(_)),
            path: String::from(&cookie.path),
            expires: match &cookie.expires {
                CookieExpiration::AtUtc(expires) => {
                    Some(self::timestamp_from_second(expires.unix_timestamp()))
                }
                CookieExpiration::SessionEnd => None,
            },
            http_only: cookie.http_only().unwrap_or(false),
            secure: cookie.secure().unwrap_or(false),
            same_site: cookie.same_site(),
        }
    }

    fn parse_raw(raw: &str, domain: &str) -> anyhow::Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(Self {
                domain: domain.to_string(),
                host_only: true,
                path: "/".to_string(),
                ..Default::default()
            });
        }

        let raw_cookie = RawCookie::parse(raw).context("invalid cookie")?;
        if [
            "Expires",
            "Max-Age",
            "Domain",
            "Path",
            "Secure",
            "HttpOnly",
            "SameSite",
            "Partitioned",
        ]
        .iter()
        .any(|attribute_name| raw_cookie.name().eq_ignore_ascii_case(attribute_name))
        {
            return Err(ParseError::MissingPair).context("invalid cookie");
        }

        let expires = match raw_cookie.max_age() {
            Some(max_age) => Some(self::timestamp_from_second(
                Timestamp::now()
                    .as_second()
                    .saturating_add(max_age.whole_seconds()),
            )),
            None => raw_cookie
                .expires_datetime()
                .map(|expires| self::timestamp_from_second(expires.unix_timestamp())),
        };

        Ok(Self {
            name: raw_cookie.name().to_string(),
            value: raw_cookie.value().to_string(),
            domain: raw_cookie.domain().unwrap_or(domain).to_string(),
            host_only: raw_cookie.domain().is_none(),
            path: raw_cookie.path().unwrap_or_default().to_string(),
            expires,
            http_only: raw_cookie.http_only().unwrap_or(false),
            secure: raw_cookie.secure().unwrap_or(false),
            same_site: raw_cookie.same_site(),
        })
    }

    fn raw_cookie(&self) -> RawCookie<'static> {
        let mut raw_cookie = RawCookie::new(self.name.trim().to_string(), self.value.clone());
        let path = self.path.trim();
        if !path.is_empty() {
            raw_cookie.set_path(path.to_string());
        }
        if !self.host_only {
            raw_cookie.set_domain(self.domain.trim().to_string());
        }
        if let Some(expires) = self.expires {
            raw_cookie.set_expires(
                OffsetDateTime::from_unix_timestamp(expires.as_second())
                    .expect("timestamp should fit in OffsetDateTime"),
            );
        }
        raw_cookie.set_http_only(self.http_only);
        raw_cookie.set_secure(self.secure);
        raw_cookie.set_same_site(self.same_site);
        raw_cookie
    }

    fn cookie(&self) -> anyhow::Result<Cookie<'static>> {
        anyhow::ensure!(!self.name.trim().is_empty(), "name is required");
        let domain = self.domain.trim();
        anyhow::ensure!(!domain.is_empty(), "domain is required");
        if let Some(expires) = self.expires {
            anyhow::ensure!(expires > Timestamp::now(), "expiry must be in the future");
        }

        let domain = domain
            .split_once("://")
            .map_or(domain, |(_, domain)| domain);
        let url = Url::parse(&format!("https://{domain}"))
            .with_context(|| format!("invalid domain {domain:?}"))?;
        let host = url
            .host_str()
            .with_context(|| format!("invalid domain {domain:?}"))?;
        let fields = CookieFields {
            domain: host.to_string(),
            ..self.clone()
        };
        Ok(Cookie::try_from_raw_cookie(&fields.raw_cookie(), &url)?)
    }
}

fn timestamp_from_second(second: i64) -> Timestamp {
    Timestamp::from_second(second.clamp(Timestamp::MIN.as_second(), Timestamp::MAX.as_second()))
        .expect("clamped second should be a valid timestamp")
}

fn format_expires(expires: Timestamp) -> String {
    expires
        .to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

fn parse_expires(expires: &str) -> anyhow::Result<Option<Timestamp>> {
    let expires = expires.trim();
    if expires.is_empty() || expires.eq_ignore_ascii_case("session") {
        return Ok(None);
    }
    let timestamp = if let Ok(timestamp) = expires.parse::<Timestamp>() {
        Some(timestamp)
    } else if let Ok(date_time) = expires.parse::<DateTime>() {
        date_time
            .to_zoned_datetime(TimeZone::system())
            .ok()
            .as_ref()
            .map(ZonedDateTime::timestamp)
    } else if let Ok(span) = expires.parse::<Span>() {
        ZonedDateTime::now()
            .checked_add(span)
            .ok()
            .as_ref()
            .map(ZonedDateTime::timestamp)
    } else {
        None
    };
    let Some(timestamp) = timestamp else {
        anyhow::bail!("invalid expiry {expires:?}, use an ISO 8601 date or a duration like 7d");
    };
    Ok(Some(timestamp))
}

struct CookieChip {
    cookie_key: CookieKey,
    show_path: bool,
}

struct CookieGroup {
    domain: String,
    cookie_count: usize,
    chips: Vec<CookieChip>,
}

impl CookieGroup {
    fn cookie_count_label(&self) -> String {
        match (self.chips.len(), self.cookie_count) {
            (_, 1) => "1 cookie".to_string(),
            (visible_count, total_count) if visible_count < total_count => {
                format!("{visible_count} of {total_count} cookies")
            }
            (_, total_count) => format!("{total_count} cookies"),
        }
    }
}

struct CookiesEditor {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    filter_editor: Entity<Editor>,
    edit_mode: CookieEditMode,
    groups: Vec<CookieGroup>,
    has_cookies: bool,
    list_state: ListState,
    _subscriptions: Vec<Subscription>,
}

impl CookiesEditor {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter cookies…", cx);
            editor
        });
        let cookie_store = project.read(cx).cookie_store().clone();
        let subscriptions = vec![
            cx.subscribe(
                &filter_editor,
                |cookies_editor, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        cookies_editor.update_groups(cx);
                    }
                },
            ),
            cx.subscribe(
                &cookie_store,
                |cookies_editor, _, event: &CookieStoreEvent, cx| match event {
                    CookieStoreEvent::CookiesChanged => cookies_editor.update_groups(cx),
                },
            ),
        ];

        let mut cookies_editor = Self {
            workspace,
            project,
            focus_handle: cx.focus_handle(),
            filter_editor,
            edit_mode: CookieEditMode::Fields,
            groups: Vec::new(),
            has_cookies: false,
            list_state: ListState::new(0, ListAlignment::Top, gpui::px(1.0)).measure_all(),
            _subscriptions: subscriptions,
        };
        cookies_editor.update_groups(cx);
        cookies_editor
    }

    fn cookies(&self, cx: &App) -> Vec<Cookie<'static>> {
        self.project
            .read(cx)
            .cookie_store()
            .read(cx)
            .cookies()
            .cloned()
            .collect()
    }

    fn set_cookies(&self, cookies: Vec<Cookie<'static>>, cx: &mut Context<Self>) {
        let cookie_store = self.project.read(cx).cookie_store().clone();
        cookie_store.update(cx, |cookie_store, cx| {
            cookie_store.set_cookies(cookies, cx);
        });
    }

    fn update_groups(&mut self, cx: &mut Context<Self>) {
        let cookie_keys = self
            .project
            .read(cx)
            .cookie_store()
            .read(cx)
            .cookies()
            .map(CookieKey::for_cookie)
            .collect::<Vec<_>>();
        let filter = self.filter_editor.read(cx).text(cx).trim().to_lowercase();
        let has_cookies = !cookie_keys.is_empty();

        let mut name_counts = HashMap::<(&str, &str), usize>::new();
        for cookie_key in &cookie_keys {
            *name_counts
                .entry((cookie_key.domain.as_str(), cookie_key.name.as_str()))
                .or_default() += 1;
        }
        let show_paths = cookie_keys
            .iter()
            .map(|cookie_key| {
                name_counts
                    .get(&(cookie_key.domain.as_str(), cookie_key.name.as_str()))
                    .is_some_and(|count| *count > 1)
            })
            .collect::<Vec<_>>();

        let mut groups = Vec::<CookieGroup>::new();
        let mut group_indices = HashMap::<String, usize>::new();
        for (cookie_key, show_path) in cookie_keys.into_iter().zip(show_paths) {
            let group_index = *group_indices
                .entry(cookie_key.domain.clone())
                .or_insert_with(|| {
                    groups.push(CookieGroup {
                        domain: cookie_key.domain.clone(),
                        cookie_count: 0,
                        chips: Vec::new(),
                    });
                    groups.len() - 1
                });
            let group = groups
                .get_mut(group_index)
                .expect("cookie group should exist");
            group.cookie_count += 1;
            if cookie_key.domain.to_lowercase().contains(&filter)
                || cookie_key.name.to_lowercase().contains(&filter)
            {
                group.chips.push(CookieChip {
                    cookie_key,
                    show_path,
                });
            }
        }
        groups.retain(|group| !group.chips.is_empty());

        let scroll_top = self.list_state.logical_scroll_top();
        self.list_state.splice(0..self.groups.len(), groups.len());
        self.list_state.scroll_to(scroll_top);
        self.groups = groups;
        self.has_cookies = has_cookies;
        cx.notify();
    }

    fn open_cookie_editor_modal(
        &self,
        cookie_key: Option<CookieKey>,
        domain: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fields = match &cookie_key {
            Some(cookie_key) => {
                let Some(cookie) = self
                    .cookies(cx)
                    .into_iter()
                    .find(|cookie| CookieKey::for_cookie(cookie) == *cookie_key)
                else {
                    return;
                };
                CookieFields::for_cookie(&cookie)
            }
            None => CookieFields {
                domain: domain.unwrap_or_default(),
                host_only: true,
                path: "/".to_string(),
                ..Default::default()
            },
        };
        window.focus(&self.focus_handle, cx);

        let cookies_editor = cx.entity();
        let edit_mode = self.edit_mode;
        if let Err(error) = self.workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                CookieEditorModal::new(cookies_editor, cookie_key, &fields, edit_mode, window, cx)
            });
        }) {
            log::debug!("Failed to open cookie editor modal: {error:?}");
        }
    }

    fn focus_search(
        &mut self,
        _: &actions::search::FocusSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .filter_editor
            .focus_handle(cx)
            .contains_focused(window, cx)
        {
            self.filter_editor.update(cx, |editor, cx| {
                editor.select_all(&actions::editor::SelectAll, window, cx);
            });
        } else {
            window.focus(&self.filter_editor.focus_handle(cx), cx);
        }
    }

    fn save_cookie(
        &self,
        cookie_key: Option<&CookieKey>,
        cookie: Cookie<'static>,
        cx: &mut Context<Self>,
    ) {
        let saved_cookie_key = CookieKey::for_cookie(&cookie);
        let mut cookie = Some(cookie);
        let mut cookies = self
            .cookies(cx)
            .into_iter()
            .filter_map(|existing_cookie| {
                let existing_cookie_key = CookieKey::for_cookie(&existing_cookie);
                if Some(&existing_cookie_key) == cookie_key {
                    cookie.take()
                } else if existing_cookie_key == saved_cookie_key {
                    None
                } else {
                    Some(existing_cookie)
                }
            })
            .collect::<Vec<_>>();
        cookies.extend(cookie);
        self.set_cookies(cookies, cx);
    }

    fn delete_cookies(&self, should_delete: impl Fn(&CookieKey) -> bool, cx: &mut Context<Self>) {
        let cookies = self
            .cookies(cx)
            .into_iter()
            .filter(|cookie| !should_delete(&CookieKey::for_cookie(cookie)))
            .collect();
        self.set_cookies(cookies, cx);
    }

    fn clear_cookies(&self, domain: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (message, operation) = match &domain {
            Some(domain) => (format!("Clear all cookies for {domain}?"), "Clear"),
            None => ("Clear all cookies?".to_string(), "Clear All"),
        };
        let answer = window.prompt(
            PromptLevel::Info,
            &message,
            Some("This cannot be undone."),
            &[operation, "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |cookies_editor, cx| {
            if answer.await != Ok(0) {
                return anyhow::Ok(());
            }

            cookies_editor.update(cx, |cookies_editor, cx| match &domain {
                Some(domain) => {
                    cookies_editor.delete_cookies(|cookie_key| &cookie_key.domain == domain, cx);
                }
                None => cookies_editor.set_cookies(Vec::new(), cx),
            })
        })
        .detach_and_log_err(cx);
    }

    fn render_group(
        &self,
        group_index: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group = self
            .groups
            .get(group_index)
            .expect("cookie group should exist");
        let domain = group.domain.clone();
        let cookie_count = group.cookie_count_label();
        let theme_colors = cx.theme().colors();
        let chips = group
            .chips
            .iter()
            .enumerate()
            .map(|(chip_index, chip)| {
                let cookie_key = chip.cookie_key.clone();

                ButtonLike::new(("cookie", chip_index))
                    .variant(ButtonVariant::OutlinedGhost)
                    .size(ButtonSize::Medium)
                    .on_click(cx.listener({
                        let cookie_key = cookie_key.clone();
                        move |cookies_editor, _, window, cx| {
                            cookies_editor.open_cookie_editor_modal(
                                Some(cookie_key.clone()),
                                None,
                                window,
                                cx,
                            );
                        }
                    }))
                    .child(
                        gpui::div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Text::new(util::truncate_and_trailoff(
                                    &cookie_key.name,
                                    MAX_COOKIE_NAME_LENGTH,
                                ))
                                .single_line(),
                            )
                            .when(chip.show_path, |this| {
                                this.child(
                                    Text::new(util::truncate_and_trailoff(
                                        &cookie_key.path,
                                        MAX_COOKIE_PATH_LENGTH,
                                    ))
                                    .size(TextSize::XSmall)
                                    .color(Color::Muted)
                                    .alpha(0.7)
                                    .single_line(),
                                )
                            })
                            .child(
                                IconButton::new(("delete-cookie", chip_index), IconAsset::Close)
                                    .variant(ButtonVariant::Ghost)
                                    .icon_color(Color::Muted)
                                    .hover_icon_color(Color::Selected)
                                    .size(ButtonSize::None)
                                    .width(gpui::rems(1.0))
                                    .height(gpui::rems(1.0))
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Delete Cookie"))
                                    .on_click(cx.listener(move |cookies_editor, _, _, cx| {
                                        cookies_editor.delete_cookies(
                                            |other_cookie_key| *other_cookie_key == cookie_key,
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        gpui::div()
            .id(("cookie-group", group_index))
            .flex()
            .flex_col()
            .w_full()
            .gap_2()
            .px_3()
            .py_3()
            .border_b_1()
            .border_color(theme_colors.border_variant)
            .child(
                gpui::div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Text::new(domain.clone()).weight(FontWeight::MEDIUM))
                    .child(
                        Text::new(cookie_count)
                            .size(TextSize::Small)
                            .color(Color::Muted),
                    )
                    .child(gpui::div().flex_1())
                    .child(
                        IconButton::new(("clear-domain", group_index), IconAsset::Close)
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
                            .tooltip(Tooltip::text("Clear Domain"))
                            .on_click(cx.listener({
                                let domain = domain.clone();
                                move |cookies_editor, _, window, cx| {
                                    cookies_editor.clear_cookies(Some(domain.clone()), window, cx);
                                }
                            })),
                    ),
            )
            .child(
                gpui::div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(chips)
                    .child(self::add_cookie_button(
                        ("add-domain-cookie", group_index),
                        Some(domain),
                        ButtonSize::Medium,
                        cx,
                    )),
            )
            .into_any_element()
    }
}

impl EventEmitter<()> for CookiesEditor {}

impl Focusable for CookiesEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CookiesEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_colors = cx.theme().colors();
        let panel_background = theme_colors.panel_background;
        let border = theme_colors.border;
        let panel_tab_bar_background = theme_colors.panel_tab_bar_background;
        let scrollbar_track_background = theme_colors.scrollbar_track_background;
        let has_cookies = self.has_cookies;
        let has_project = self.project.read(cx).root_worktree(cx).is_some();
        let content = if self.groups.is_empty() {
            let message = if !has_project {
                "No cookies available in this context."
            } else if has_cookies {
                "No cookies match the filter."
            } else {
                "No cookies yet. Cookies from Set-Cookie response headers appear here."
            };
            gpui::div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(Text::new(message).size(TextSize::Small).color(Color::Muted))
                .into_any_element()
        } else {
            gpui::div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    gpui::list(
                        self.list_state.clone(),
                        cx.processor(|cookies_editor, group_index, window, cx| {
                            cookies_editor.render_group(group_index, window, cx)
                        }),
                    )
                    .size_full(),
                )
                .custom_scrollbars(
                    Scrollbars::new(ScrollAxes::Vertical)
                        .id("cookies-scrollbar")
                        .tracked_scroll_handle(&self.list_state)
                        .with_track_along(
                            ScrollAxes::Vertical,
                            scrollbar_track_background,
                            TrackLayout::Overlay,
                        ),
                    window,
                    cx,
                )
                .into_any_element()
        };
        gpui::div()
            .key_context("CookiesEditor")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(
                move |cookies_editor,
                      _: &actions::cookies_editor::OpenAddCookieModal,
                      window,
                      cx| {
                    if has_project {
                        cookies_editor.open_cookie_editor_modal(None, None, window, cx);
                    }
                },
            ))
            .flex()
            .flex_col()
            .size_full()
            .bg(panel_background)
            .when(has_project, |this| {
                this.child(
                    gpui::div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .w_full()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(border)
                        .bg(panel_tab_bar_background)
                        .child(self::input_box(&self.filter_editor, cx))
                        .child(
                            self::add_cookie_button("add-cookie", None, ButtonSize::Large, cx)
                                .key_binding(
                                    KeyBinding::for_action_in(
                                        &actions::cookies_editor::OpenAddCookieModal,
                                        &self.focus_handle,
                                        cx,
                                    )
                                    .size(ui::rems_from_px(12.0_f32)),
                                ),
                        )
                        .child(
                            Button::new("clear-all-cookies", "Clear All Cookies")
                                .variant(ButtonVariant::OutlinedGhost)
                                .size(ButtonSize::Large)
                                .disabled(!has_cookies)
                                .on_click(cx.listener(|cookies_editor, _, window, cx| {
                                    cookies_editor.clear_cookies(None, window, cx);
                                })),
                        ),
                )
            })
            .child(content)
    }
}

impl Item for CookiesEditor {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        "Cookies".into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconAsset::Cookie))
    }
}

impl SerializableItem for CookiesEditor {
    fn serialized_item_kind() -> &'static str {
        "CookiesEditor"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        delete_unloaded_items(
            alive_items,
            workspace_id,
            "cookies_editor",
            &CookiesEditorDb::global(cx),
            cx,
        )
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        let cookies_editor_db = CookiesEditorDb::global(cx);
        window.spawn(cx, async move |cx| {
            if cookies_editor_db
                .get_cookies_editor(item_id, workspace_id)?
                .is_some()
            {
                cx.update(|window, cx| {
                    cx.new(|cx| CookiesEditor::new(workspace, project, window, cx))
                })
            } else {
                Err(anyhow!("no cookies editor to deserialize"))
            }
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let cookies_editor_db = CookiesEditorDb::global(cx);
        Some(cx.background_spawn(async move {
            cookies_editor_db
                .save_cookies_editor(item_id, workspace_id)
                .await
                .context("failed to save cookies editor")
        }))
    }

    fn should_serialize(&self, (): &Self::Event) -> bool {
        false
    }
}

fn add_cookie_button(
    id: impl Into<ElementId>,
    domain: Option<String>,
    size: ButtonSize,
    cx: &Context<CookiesEditor>,
) -> Button {
    Button::new(id, "Add Cookie")
        .start_icon(
            Icon::new(IconAsset::Plus)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
        .variant(ButtonVariant::OutlinedGhost)
        .size(size)
        .on_click(cx.listener(move |cookies_editor, _, window, cx| {
            cookies_editor.open_cookie_editor_modal(None, domain.clone(), window, cx);
        }))
}

fn input_box(editor: &Entity<Editor>, cx: &mut App) -> Div {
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
        .border_color(theme_colors.border_variant)
        .bg(theme_colors.editor_background)
        .track_focus(&focus_handle)
        .focus(|this| this.border_color(theme_colors.border_focused))
        .child(editor.clone())
}

struct CookieEditorModal {
    cookies_editor: Entity<CookiesEditor>,
    cookie_key: Option<CookieKey>,
    edit_mode: CookieEditMode,
    name: Entity<Editor>,
    value: Entity<Editor>,
    domain: Entity<Editor>,
    path: Entity<Editor>,
    expires: Entity<Editor>,
    raw: Entity<Editor>,
    raw_from_fields: String,
    fields_focus_handle: Option<FocusHandle>,
    raw_focus_handle: Option<FocusHandle>,
    host_only: bool,
    http_only: bool,
    secure: bool,
    same_site: Option<SameSite>,
    error: Option<SharedString>,
    scroll_handle: ScrollHandle,
    _editor_subscriptions: Vec<Subscription>,
}

impl CookieEditorModal {
    fn new(
        cookies_editor: Entity<CookiesEditor>,
        cookie_key: Option<CookieKey>,
        fields: &CookieFields,
        edit_mode: CookieEditMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| Editor::single_line(window, cx));
        let value = cx.new(|cx| Editor::single_line(window, cx));
        let domain = cx.new(|cx| Editor::single_line(window, cx));
        let path = cx.new(|cx| Editor::single_line(window, cx));
        let expires = cx.new(|cx| Editor::single_line(window, cx));
        let raw = cx.new(|cx| Editor::auto_height(3, Some(8), window, cx));
        let editor_subscriptions = [&name, &value, &domain, &path, &expires, &raw]
            .into_iter()
            .map(|editor| {
                cx.subscribe(editor, |cookie_editor_modal, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        cookie_editor_modal.error = None;
                        cx.notify();
                    }
                })
            })
            .collect();

        let mut cookie_editor_modal = Self {
            cookies_editor,
            cookie_key,
            edit_mode,
            name,
            value,
            domain,
            path,
            expires,
            raw,
            raw_from_fields: String::new(),
            fields_focus_handle: None,
            raw_focus_handle: None,
            host_only: true,
            http_only: false,
            secure: false,
            same_site: None,
            error: None,
            scroll_handle: ScrollHandle::new(),
            _editor_subscriptions: editor_subscriptions,
        };
        cookie_editor_modal.set_fields(fields, window, cx);
        cookie_editor_modal
    }

    fn set_fields(&mut self, fields: &CookieFields, window: &mut Window, cx: &mut App) {
        let raw = if fields.name.trim().is_empty() && fields.value.is_empty() {
            String::new()
        } else {
            fields.raw_cookie().to_string()
        };
        let expires = fields.expires.map_or_default(self::format_expires);
        for (editor, text) in [
            (&self.name, fields.name.as_str()),
            (&self.value, fields.value.as_str()),
            (&self.domain, fields.domain.as_str()),
            (&self.path, fields.path.as_str()),
            (&self.expires, expires.as_str()),
            (&self.raw, raw.as_str()),
        ] {
            editor.update(cx, |editor, cx| editor.set_text(text, window, cx));
        }
        self.raw_from_fields = raw;
        self.host_only = fields.host_only;
        self.http_only = fields.http_only;
        self.secure = fields.secure;
        self.same_site = fields.same_site;
    }

    fn fields(&self, cx: &App) -> anyhow::Result<CookieFields> {
        let domain = self.domain.read(cx).text(cx);
        if self.edit_mode == CookieEditMode::Raw {
            let raw = self.raw.read(cx).text(cx);
            if raw != self.raw_from_fields {
                return CookieFields::parse_raw(&raw, &domain);
            }
        }

        Ok(CookieFields {
            name: self.name.read(cx).text(cx),
            value: self.value.read(cx).text(cx),
            domain,
            host_only: self.host_only,
            path: self.path.read(cx).text(cx),
            expires: self::parse_expires(&self.expires.read(cx).text(cx))?,
            http_only: self.http_only,
            secure: self.secure,
            same_site: self.same_site,
        })
    }

    fn set_edit_mode(
        &mut self,
        edit_mode: CookieEditMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit_mode == edit_mode {
            return;
        }

        match self.fields(cx) {
            Ok(fields) => self.set_fields(&fields, window, cx),
            Err(error) => {
                self.error = Some(util::capitalize(&format!("{error:#}")).into());
                cx.notify();
                return;
            }
        }

        let focused = window.focused(cx);
        match self.edit_mode {
            CookieEditMode::Fields => self.fields_focus_handle = focused,
            CookieEditMode::Raw => self.raw_focus_handle = focused,
        }
        self.edit_mode = edit_mode;
        self.error = None;
        self.cookies_editor.update(cx, |cookies_editor, _| {
            cookies_editor.edit_mode = edit_mode;
        });
        let focus_handle = match edit_mode {
            CookieEditMode::Fields => self.fields_focus_handle.clone(),
            CookieEditMode::Raw => self.raw_focus_handle.clone(),
        }
        .unwrap_or_else(|| self.focus_handle(cx));
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    fn cancel(&mut self, _: &actions::menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &actions::menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        self.save_or_display_error(cx);
    }

    fn save_or_display_error(&mut self, cx: &mut Context<Self>) {
        match self.fields(cx).and_then(|fields| fields.cookie()) {
            Ok(cookie) => {
                let cookie_key = self.cookie_key.clone();
                self.cookies_editor.update(cx, |cookies_editor, cx| {
                    cookies_editor.save_cookie(cookie_key.as_ref(), cookie, cx);
                });
                cx.emit(DismissEvent);
            }
            Err(error) => {
                self.error = Some(util::capitalize(&format!("{error:#}")).into());
                cx.notify();
            }
        }
    }

    fn render_form(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let field = |label: &'static str, control: AnyElement| {
            gpui::div()
                .flex()
                .items_start()
                .w_full()
                .gap_3()
                .child(
                    gpui::div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .w(gpui::rems(7.0))
                        .min_h_8()
                        .child(Text::new(label).size(TextSize::Small).color(Color::Default)),
                )
                .child(
                    gpui::div()
                        .flex()
                        .flex_1()
                        .items_center()
                        .min_w_0()
                        .min_h_8()
                        .child(control),
                )
        };
        let form = gpui::div().flex().flex_col().w_full().gap_3();

        match self.edit_mode {
            CookieEditMode::Raw => form
                .child(field(
                    "Domain",
                    self::input_box(&self.domain, cx).into_any_element(),
                ))
                .child(field(
                    "Cookie",
                    self::input_box(&self.raw, cx).into_any_element(),
                )),
            CookieEditMode::Fields => {
                let same_site = self.same_site;
                let cookie_editor_modal = cx.weak_entity();
                let context_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                    for same_site_option in [
                        None,
                        Some(SameSite::Lax),
                        Some(SameSite::Strict),
                        Some(SameSite::None),
                    ] {
                        let cookie_editor_modal = cookie_editor_modal.clone();
                        menu = menu.toggleable_entry(
                            self::same_site_display_name(same_site_option),
                            same_site_option == same_site,
                            IconPosition::End,
                            None,
                            move |_, cx| {
                                if let Err(error) =
                                    cookie_editor_modal.update(cx, |cookie_editor_modal, cx| {
                                        cookie_editor_modal.same_site = same_site_option;
                                        cx.notify();
                                    })
                                {
                                    log::debug!("Failed to update cookie SameSite: {error:?}");
                                }
                            },
                        );
                    }
                    menu
                });
                let http_only =
                    Checkbox::new("cookie-http-only", ToggleState::from(self.http_only)).on_click(
                        cx.listener(|cookie_editor_modal, toggle_state: &ToggleState, _, cx| {
                            cookie_editor_modal.http_only = toggle_state.selected();
                            cx.notify();
                        }),
                    );
                let secure = Checkbox::new("cookie-secure", ToggleState::from(self.secure))
                    .on_click(cx.listener(
                        |cookie_editor_modal, toggle_state: &ToggleState, _, cx| {
                            cookie_editor_modal.secure = toggle_state.selected();
                            cx.notify();
                        },
                    ));

                form.child(field(
                    "Name",
                    self::input_box(&self.name, cx).into_any_element(),
                ))
                .child(field(
                    "Value",
                    self::input_box(&self.value, cx).into_any_element(),
                ))
                .child(field(
                    "Domain",
                    self::input_box(&self.domain, cx).into_any_element(),
                ))
                .child(field(
                    "Path",
                    self::input_box(&self.path, cx).into_any_element(),
                ))
                .child(field(
                    "Expires",
                    self::input_box(&self.expires, cx).into_any_element(),
                ))
                .child(field("HttpOnly", http_only.into_any_element()))
                .child(field("Secure", secure.into_any_element()))
                .child(field(
                    "SameSite",
                    DropdownMenu::new(
                        "cookie-same-site",
                        self::same_site_display_name(same_site),
                        context_menu,
                    )
                    .variant(DropdownVariant::OutlinedGhost)
                    .trigger_size(ButtonSize::Large)
                    .trigger_icon(IconAsset::CaretDown)
                    .anchor(Anchor::TopLeft)
                    .offset(gpui::point(gpui::px(0.0), gpui::px(0.5)))
                    .into_any_element(),
                ))
            }
        }
    }
}

impl EventEmitter<DismissEvent> for CookieEditorModal {}

impl Focusable for CookieEditorModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let (first, second) = match self.edit_mode {
            CookieEditMode::Fields => (&self.name, &self.value),
            CookieEditMode::Raw => (&self.domain, &self.raw),
        };
        if first.read(cx).text(cx).trim().is_empty() {
            first.focus_handle(cx)
        } else {
            second.focus_handle(cx)
        }
    }
}

impl ModalView for CookieEditorModal {
    fn top_offset(&self, window: &Window) -> Pixels {
        window.viewport_size().height * 0.2
    }
}

impl Render for CookieEditorModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let edit_mode = self.edit_mode;
        let title = if self.cookie_key.is_some() {
            "Edit Cookie"
        } else {
            "Add Cookie"
        };
        let form = self.render_form(window, cx);
        let theme_colors = cx.theme().colors();
        let border_variant = theme_colors.border_variant;
        let scrollbar_track_background = theme_colors.scrollbar_track_background;

        gpui::div()
            .key_context("CookieEditorModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .flex()
            .flex_col()
            .w(gpui::rems(36.0))
            .max_h(window.viewport_size().height * 0.75)
            .overflow_hidden()
            .elevation_3(cx)
            .child(
                gpui::div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .px_3()
                    .pt_3()
                    .pb_2()
                    .child(Headline::new(title).size(HeadlineSize::Small))
                    .child(
                        Checkbox::new(
                            "cookie-raw",
                            ToggleState::from(edit_mode == CookieEditMode::Raw),
                        )
                        .text("Raw")
                        .on_click(cx.listener(
                            |cookie_editor_modal, toggle_state: &ToggleState, window, cx| {
                                let edit_mode = if toggle_state.selected() {
                                    CookieEditMode::Raw
                                } else {
                                    CookieEditMode::Fields
                                };
                                cookie_editor_modal.set_edit_mode(edit_mode, window, cx);
                            },
                        )),
                    ),
            )
            .child(
                gpui::div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        gpui::div()
                            .id("cookie-editor-form")
                            .flex()
                            .flex_col()
                            .track_scroll(&self.scroll_handle)
                            .size_full()
                            .overflow_y_scroll()
                            .gap_3()
                            .px_3()
                            .pb_3()
                            .child(form)
                            .when_some(self.error.clone(), |this, error| {
                                this.child(
                                    Banner::new()
                                        .severity(Severity::Error)
                                        .child(Text::new(error)),
                                )
                            }),
                    )
                    .custom_scrollbars(
                        Scrollbars::new(ScrollAxes::Vertical)
                            .id("cookie-editor-form-scrollbar")
                            .tracked_scroll_handle(&self.scroll_handle)
                            .with_track_along(
                                ScrollAxes::Vertical,
                                scrollbar_track_background,
                                TrackLayout::Overlay,
                            ),
                        window,
                        cx,
                    ),
            )
            .child(
                gpui::div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_end()
                    .w_full()
                    .gap_1()
                    .p_3()
                    .border_t_1()
                    .border_color(border_variant)
                    .child(
                        Button::new("cookie-editor-cancel", "Cancel")
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Medium)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("cookie-editor-save", "Save")
                            .variant(ButtonVariant::Solid)
                            .size(ButtonSize::Medium)
                            .on_click(cx.listener(|cookie_editor_modal, _, _, cx| {
                                cookie_editor_modal.save_or_display_error(cx);
                            })),
                    ),
            )
    }
}

fn same_site_display_name(same_site: Option<SameSite>) -> &'static str {
    match same_site {
        None => "Not Set",
        Some(SameSite::Lax) => "Lax",
        Some(SameSite::Strict) => "Strict",
        Some(SameSite::None) => "None",
    }
}

pub struct CookiesButton {
    workspace: WeakEntity<Workspace>,
    is_active: bool,
}

impl CookiesButton {
    pub fn new(workspace: &Workspace) -> Self {
        Self {
            workspace: workspace.weak_handle(),
            is_active: false,
        }
    }
}

impl Render for CookiesButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        gpui::div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                Button::new("cookies", "Cookies")
                    .variant(ButtonVariant::Ghost)
                    .text_size(TextSize::Small)
                    .color(if self.is_active {
                        Color::Selected
                    } else {
                        Color::Muted
                    })
                    .hover_color(Color::Selected)
                    .tooltip(Tooltip::for_action_title(
                        "Open Cookies",
                        &actions::zaku::OpenCookies,
                    ))
                    .on_click(cx.listener(|cookies_button, _, window, cx| {
                        if let Err(error) = cookies_button.workspace.update(cx, |workspace, cx| {
                            open_cookies_editor(workspace, window, cx);
                        }) {
                            log::debug!("Failed to open cookies: {error:?}");
                        }
                    })),
            )
            .child(Divider::vertical().color(DividerColor::Border))
    }
}

impl StatusItemView for CookiesButton {
    fn set_active_pane(
        &mut self,
        active_pane: &Entity<Pane>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_active = active_pane
            .read(cx)
            .active_item()
            .is_some_and(|item| item.downcast::<CookiesEditor>().is_some());
        if self.is_active != is_active {
            self.is_active = is_active;
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use serde_json::json;
    use std::sync::Arc;

    use fs::TempFs;
    use settings::SettingsStore;
    use theme::LoadThemes;
    use util_macros::path;
    use workspace::{AppState, WorkspaceDb, build_workspace};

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

    fn cookies_as_strings(project: &Entity<Project>, cx: &mut VisualTestContext) -> Vec<String> {
        project.read_with(cx, |project, cx| {
            project
                .cookie_store()
                .read(cx)
                .cookies()
                .map(|cookie| {
                    let domain = match &cookie.domain {
                        CookieDomain::Suffix(domain) => format!(".{domain}"),
                        domain => String::from(domain),
                    };
                    let raw_cookie: &RawCookie = cookie;
                    format!("{domain}: {raw_cookie}")
                })
                .collect()
        })
    }

    fn visible_entries_as_strings(
        cookies_editor: &Entity<CookiesEditor>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        cookies_editor.read_with(cx, |cookies_editor, _| {
            cookies_editor
                .groups
                .iter()
                .map(|group| {
                    let domain = &group.domain;
                    let cookie_count = group.cookie_count_label();
                    let chips = group
                        .chips
                        .iter()
                        .map(|chip| {
                            let CookieKey { name, path, .. } = &chip.cookie_key;
                            if chip.show_path {
                                format!("{name} {path}")
                            } else {
                                name.clone()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{domain} ({cookie_count}): {chips}")
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn test_add_cookie(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
        init_test(app_state, cx);

        temp_fs.insert_tree(path!("project"), json!({}));

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs, &project_path, cx).await;
        let (workspace, cx) = build_workspace(&project, cx);

        cx.update(|_, cx| settings::load_default_keymap(cx));

        workspace.update_in(cx, |workspace, window, cx| {
            open_cookies_editor(workspace, window, cx);
        });
        let cookies_editor = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_item_as::<CookiesEditor>(cx).unwrap()
        });

        cx.simulate_keystrokes("secondary-n");
        let modal = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_modal::<CookieEditorModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Fields);
            assert!(modal.name.read(cx).is_focused(window));
        });

        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, _| {
            assert_eq!(modal.error, Some("Name is required".into()));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.name.update(cx, |editor, cx| {
                editor.set_text("session", window, cx);
            });
            modal.value.update(cx, |editor, cx| {
                editor.set_text("client", window, cx);
            });
        });
        modal.read_with(cx, |modal, _| {
            assert_eq!(modal.error, None);
        });
        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, _| {
            assert_eq!(modal.error, Some("Domain is required".into()));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.domain.update(cx, |editor, cx| {
                editor.set_text("https://api.zaku.dev", window, cx);
            });
            modal.expires.update(cx, |editor, cx| {
                editor.set_text("tomorrow", window, cx);
            });
        });
        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, _| {
            assert_eq!(
                modal.error,
                Some(
                    r#"Invalid expiry "tomorrow", use an ISO 8601 date or a duration like 7d"#
                        .into()
                )
            );
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.expires.update(cx, |editor, cx| {
                editor.set_text("9000y", window, cx);
            });
        });
        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, _| {
            assert_eq!(
                modal.error,
                Some(
                    r#"Invalid expiry "9000y", use an ISO 8601 date or a duration like 7d"#.into()
                )
            );
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.expires.update(cx, |editor, cx| {
                editor.set_text("2020-01-01T00:00:00Z", window, cx);
            });
        });
        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, _| {
            assert_eq!(modal.error, Some("Expiry must be in the future".into()));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.expires.update(cx, |editor, cx| {
                editor.set_text("2099-12-31T23:59:59Z", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-http-only").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-secure").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        let button_bounds = cx.debug_bounds("BUTTON-cookie-same-site").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        // Popover menus defer focus until the second frame.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        let menu_item_bounds = cx.debug_bounds("MENU_ITEM-Lax").unwrap();
        cx.simulate_click(menu_item_bounds.center(), Modifiers::default());
        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.active_modal::<CookieEditorModal>(cx).is_none());
        });
        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "api.zaku.dev: session=client; HttpOnly; SameSite=Lax; Secure; Path=/; Expires=Thu, 31 Dec 2099 23:59:59 GMT"
            ]
        );
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &["api.zaku.dev (1 cookie): session"]
        );

        cx.simulate_keystrokes("secondary-n");
        let modal = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_modal::<CookieEditorModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            window.focus(&modal.value.focus_handle(cx), cx);
            modal.value.update(cx, |editor, cx| {
                editor.set_text("dark", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(modal.domain.read(cx).text(cx), "");
            assert_eq!(modal.raw.read(cx).text(cx), "=dark; Path=/");
            assert!(modal.domain.read(cx).is_focused(window));
        });

        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Fields);
            assert_eq!(modal.error, None);
            assert_eq!(modal.name.read(cx).text(cx), "");
            assert_eq!(modal.value.read(cx).text(cx), "dark");
            assert!(modal.value.read(cx).is_focused(window));
        });

        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert!(modal.domain.read(cx).is_focused(window));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.domain.update(cx, |editor, cx| {
                editor.set_text("api.zaku.dev", window, cx);
            });
            window.focus(&modal.raw.focus_handle(cx), cx);
            modal.raw.update(cx, |editor, cx| {
                editor.set_text("theme", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, _| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(
                modal.error,
                Some("Invalid cookie: the cookie is missing a name/value pair".into())
            );
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.raw.update(cx, |editor, cx| {
                editor.set_text("Path=/; Secure", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, _| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(
                modal.error,
                Some("Invalid cookie: the cookie is missing a name/value pair".into())
            );
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.raw.update(cx, |editor, cx| {
                editor.set_text("theme=dark; Secure", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Fields);
            assert_eq!(modal.error, None);
            assert_eq!(modal.name.read(cx).text(cx), "theme");
            assert_eq!(modal.value.read(cx).text(cx), "dark");
            assert_eq!(modal.domain.read(cx).text(cx), "api.zaku.dev");
            assert_eq!(modal.path.read(cx).text(cx), "");
            assert_eq!(modal.expires.read(cx).text(cx), "");
            assert!(modal.host_only);
            assert!(!modal.http_only);
            assert!(modal.secure);
            assert_eq!(modal.same_site, None);
            assert!(modal.value.read(cx).is_focused(window));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.expires.update(cx, |editor, cx| {
                editor.set_text("Session", window, cx);
            });
            window.focus(&modal.path.focus_handle(cx), cx);
        });
        let button_bounds = cx.debug_bounds("BUTTON-cookie-same-site").unwrap();
        cx.simulate_click(button_bounds.center(), Modifiers::default());
        // Popover menus defer focus until the second frame.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        assert!(cx.debug_bounds("MENU_ITEM-Lax").is_some());
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(modal.raw.read(cx).text(cx), "theme=dark; Secure");
            assert!(modal.raw.read(cx).is_focused(window));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.raw.update(cx, |editor, cx| {
                editor.set_text("", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Fields);
            assert_eq!(modal.name.read(cx).text(cx), "");
            assert_eq!(modal.value.read(cx).text(cx), "");
            assert_eq!(modal.domain.read(cx).text(cx), "api.zaku.dev");
            assert_eq!(modal.path.read(cx).text(cx), "/");
            assert_eq!(modal.expires.read(cx).text(cx), "");
            assert!(modal.host_only);
            assert!(!modal.http_only);
            assert!(!modal.secure);
            assert_eq!(modal.same_site, None);
            assert!(modal.path.read(cx).is_focused(window));
        });

        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(modal.raw.read(cx).text(cx), "");
            assert!(modal.raw.read(cx).is_focused(window));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.raw.update(cx, |editor, cx| {
                editor.set_text("theme=dark; Secure", window, cx);
            });
        });
        cx.simulate_keystrokes("enter");

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.active_modal::<CookieEditorModal>(cx).is_none());
        });
        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "api.zaku.dev: session=client; HttpOnly; SameSite=Lax; Secure; Path=/; Expires=Thu, 31 Dec 2099 23:59:59 GMT",
                "api.zaku.dev: theme=dark; Secure"
            ]
        );
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &["api.zaku.dev (2 cookies): session, theme"]
        );

        let add_button_bounds = cx.debug_bounds("BUTTON-add-domain-cookie-0").unwrap();
        cx.simulate_click(add_button_bounds.center(), Modifiers::default());
        let modal = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_modal::<CookieEditorModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(modal.domain.read(cx).text(cx), "api.zaku.dev");
            assert_eq!(modal.raw.read(cx).text(cx), "");
            assert!(modal.raw.read(cx).is_focused(window));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.raw.update(cx, |editor, cx| {
                editor.set_text("lang=en; Path=/", window, cx);
            });
        });
        cx.simulate_keystrokes("enter");

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.active_modal::<CookieEditorModal>(cx).is_none());
        });
        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "api.zaku.dev: session=client; HttpOnly; SameSite=Lax; Secure; Path=/; Expires=Thu, 31 Dec 2099 23:59:59 GMT",
                "api.zaku.dev: theme=dark; Secure",
                "api.zaku.dev: lang=en; Path=/"
            ]
        );
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &["api.zaku.dev (3 cookies): session, theme, lang"]
        );
    }

    #[gpui::test]
    async fn test_edit_cookie(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
        init_test(app_state, cx);

        temp_fs.insert_tree(path!("project"), json!({}));

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs, &project_path, cx).await;
        project.update(cx, |project, cx| {
            project.cookie_store().update(cx, |cookie_store, cx| {
                cookie_store.store_response_cookies(
                    [
                        "session=server; Path=/; Secure; HttpOnly",
                        "lang=en; Path=/",
                        "theme=dark; Domain=zaku.dev; Path=/",
                    ],
                    &Url::parse("https://api.zaku.dev/session").unwrap(),
                    cx,
                );
            });
        });
        let (workspace, cx) = build_workspace(&project, cx);

        workspace.update_in(cx, |workspace, window, cx| {
            open_cookies_editor(workspace, window, cx);
        });
        let cookies_editor = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_item_as::<CookiesEditor>(cx).unwrap()
        });

        cookies_editor.update_in(cx, |cookies_editor, window, cx| {
            cookies_editor.open_cookie_editor_modal(
                Some(CookieKey {
                    domain: "api.zaku.dev".to_string(),
                    path: "/".to_string(),
                    name: "session".to_string(),
                }),
                None,
                window,
                cx,
            );
        });
        let modal = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_modal::<CookieEditorModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Fields);
            assert_eq!(modal.name.read(cx).text(cx), "session");
            assert_eq!(modal.value.read(cx).text(cx), "server");
            assert_eq!(modal.domain.read(cx).text(cx), "api.zaku.dev");
            assert_eq!(modal.path.read(cx).text(cx), "/");
            assert_eq!(modal.expires.read(cx).text(cx), "");
            assert!(modal.host_only);
            assert!(modal.http_only);
            assert!(modal.secure);
            assert_eq!(modal.same_site, None);
            assert!(modal.value.read(cx).is_focused(window));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.value.update(cx, |editor, cx| {
                editor.set_text("client", window, cx);
            });
        });
        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.active_modal::<CookieEditorModal>(cx).is_none());
        });
        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "api.zaku.dev: session=client; HttpOnly; Secure; Path=/",
                "api.zaku.dev: lang=en; Path=/",
                ".zaku.dev: theme=dark; Path=/; Domain=zaku.dev"
            ]
        );

        cookies_editor.update_in(cx, |cookies_editor, window, cx| {
            cookies_editor.open_cookie_editor_modal(
                Some(CookieKey {
                    domain: "api.zaku.dev".to_string(),
                    path: "/".to_string(),
                    name: "lang".to_string(),
                }),
                None,
                window,
                cx,
            );
        });
        let modal = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_modal::<CookieEditorModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            modal.name.update(cx, |editor, cx| {
                editor.set_text("session", window, cx);
            });
        });
        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());

        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "api.zaku.dev: session=en; Path=/",
                ".zaku.dev: theme=dark; Path=/; Domain=zaku.dev"
            ]
        );
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &[
                "api.zaku.dev (1 cookie): session",
                "zaku.dev (1 cookie): theme"
            ]
        );

        let theme_cookie_key = CookieKey {
            domain: "zaku.dev".to_string(),
            path: "/".to_string(),
            name: "theme".to_string(),
        };
        cookies_editor.update_in(cx, |cookies_editor, window, cx| {
            cookies_editor.open_cookie_editor_modal(
                Some(theme_cookie_key.clone()),
                None,
                window,
                cx,
            );
        });
        let modal = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_modal::<CookieEditorModal>(cx).unwrap()
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(modal.domain.read(cx).text(cx), "zaku.dev");
            assert_eq!(
                modal.raw.read(cx).text(cx),
                "theme=dark; Path=/; Domain=zaku.dev"
            );
            assert!(modal.raw.read(cx).is_focused(window));
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.raw.update(cx, |editor, cx| {
                editor.set_text("theme=light; Path=/; Domain=zaku.dev", window, cx);
            });
        });
        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, cx| {
            assert!(modal.edit_mode == CookieEditMode::Fields);
            assert_eq!(modal.name.read(cx).text(cx), "theme");
            assert_eq!(modal.value.read(cx).text(cx), "light");
            assert_eq!(modal.domain.read(cx).text(cx), "zaku.dev");
            assert_eq!(modal.path.read(cx).text(cx), "/");
            assert_eq!(modal.expires.read(cx).text(cx), "");
            assert!(!modal.host_only);
            assert!(!modal.http_only);
            assert!(!modal.secure);
            assert_eq!(modal.same_site, None);
        });

        let checkbox_bounds = cx.debug_bounds("CHECKBOX-cookie-raw").unwrap();
        cx.simulate_click(checkbox_bounds.center(), Modifiers::default());
        modal.read_with(cx, |modal, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(
                modal.raw.read(cx).text(cx),
                "theme=light; Path=/; Domain=zaku.dev"
            );
        });

        let save_button_bounds = cx.debug_bounds("BUTTON-cookie-editor-save").unwrap();
        cx.simulate_click(save_button_bounds.center(), Modifiers::default());

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.active_modal::<CookieEditorModal>(cx).is_none());
        });
        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "api.zaku.dev: session=en; Path=/",
                ".zaku.dev: theme=light; Path=/; Domain=zaku.dev"
            ]
        );

        cookies_editor.update_in(cx, |cookies_editor, window, cx| {
            cookies_editor.open_cookie_editor_modal(Some(theme_cookie_key), None, window, cx);
        });
        let modal = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_modal::<CookieEditorModal>(cx).unwrap()
        });
        modal.read_with(cx, |modal, cx| {
            assert!(modal.edit_mode == CookieEditMode::Raw);
            assert_eq!(
                modal.raw.read(cx).text(cx),
                "theme=light; Path=/; Domain=zaku.dev"
            );
        });
    }

    #[gpui::test]
    async fn test_delete_cookie(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
        init_test(app_state, cx);

        temp_fs.insert_tree(path!("project"), json!({}));

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs, &project_path, cx).await;
        project.update(cx, |project, cx| {
            project.cookie_store().update(cx, |cookie_store, cx| {
                cookie_store.store_response_cookies(
                    ["session=server; Path=/"],
                    &Url::parse("https://api.zaku.dev/session").unwrap(),
                    cx,
                );
                cookie_store.store_response_cookies(
                    ["session=server; Path=/settings"],
                    &Url::parse("https://api.zaku.dev/settings").unwrap(),
                    cx,
                );
            });
        });
        let (workspace, cx) = build_workspace(&project, cx);

        workspace.update_in(cx, |workspace, window, cx| {
            open_cookies_editor(workspace, window, cx);
        });
        let cookies_editor = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_item_as::<CookiesEditor>(cx).unwrap()
        });
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &["api.zaku.dev (2 cookies): session /, session /settings"]
        );

        let delete_button_bounds = cx.debug_bounds("ICON_BUTTON-delete-cookie-1").unwrap();
        cx.simulate_click(delete_button_bounds.center(), Modifiers::default());

        assert_eq!(
            cookies_as_strings(&project, cx),
            &["api.zaku.dev: session=server; Path=/"]
        );
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &["api.zaku.dev (1 cookie): session"]
        );
    }

    #[gpui::test]
    async fn test_clear_cookies(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
        init_test(app_state, cx);

        temp_fs.insert_tree(path!("project"), json!({}));

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs, &project_path, cx).await;
        project.update(cx, |project, cx| {
            project.cookie_store().update(cx, |cookie_store, cx| {
                cookie_store.store_response_cookies(
                    ["session=server; Path=/", "lang=en; Path=/"],
                    &Url::parse("https://api.zaku.dev/session").unwrap(),
                    cx,
                );
                cookie_store.store_response_cookies(
                    ["lang=en; Path=/"],
                    &Url::parse("https://zaku.dev/").unwrap(),
                    cx,
                );
                cookie_store.store_response_cookies(
                    ["theme=dark; Path=/"],
                    &Url::parse("https://docs.zaku.dev/").unwrap(),
                    cx,
                );
            });
        });
        let (workspace, cx) = build_workspace(&project, cx);

        workspace.update_in(cx, |workspace, window, cx| {
            open_cookies_editor(workspace, window, cx);
        });
        let cookies_editor = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_item_as::<CookiesEditor>(cx).unwrap()
        });
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &[
                "api.zaku.dev (2 cookies): session, lang",
                "zaku.dev (1 cookie): lang",
                "docs.zaku.dev (1 cookie): theme"
            ]
        );

        let clear_button_bounds = cx.debug_bounds("ICON_BUTTON-clear-domain-0").unwrap();
        cx.simulate_click(clear_button_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "api.zaku.dev: session=server; Path=/",
                "api.zaku.dev: lang=en; Path=/",
                "zaku.dev: lang=en; Path=/",
                "docs.zaku.dev: theme=dark; Path=/"
            ]
        );

        cx.simulate_click(clear_button_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Clear");
        cx.run_until_parked();

        assert_eq!(
            cookies_as_strings(&project, cx),
            &[
                "zaku.dev: lang=en; Path=/",
                "docs.zaku.dev: theme=dark; Path=/"
            ]
        );
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &[
                "zaku.dev (1 cookie): lang",
                "docs.zaku.dev (1 cookie): theme"
            ]
        );

        let clear_button_bounds = cx.debug_bounds("BUTTON-clear-all-cookies").unwrap();
        cx.simulate_click(clear_button_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Clear All");
        cx.run_until_parked();

        assert_eq!(cookies_as_strings(&project, cx), Vec::<String>::new());
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            Vec::<String>::new()
        );
        cookies_editor.read_with(cx, |cookies_editor, _| {
            assert!(!cookies_editor.has_cookies);
        });
    }

    #[gpui::test]
    async fn test_filter_cookies(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
        init_test(app_state, cx);

        temp_fs.insert_tree(path!("project"), json!({}));

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs, &project_path, cx).await;
        project.update(cx, |project, cx| {
            project.cookie_store().update(cx, |cookie_store, cx| {
                cookie_store.store_response_cookies(
                    ["session=server; Path=/", "lang=en; Path=/"],
                    &Url::parse("https://api.zaku.dev/session").unwrap(),
                    cx,
                );
                cookie_store.store_response_cookies(
                    ["lang=en; Path=/"],
                    &Url::parse("https://zaku.dev/").unwrap(),
                    cx,
                );
            });
        });
        let (workspace, cx) = build_workspace(&project, cx);

        cx.update(|_, cx| settings::load_default_keymap(cx));

        workspace.update_in(cx, |workspace, window, cx| {
            open_cookies_editor(workspace, window, cx);
        });
        let cookies_editor = workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_item_as::<CookiesEditor>(cx).unwrap()
        });

        cx.simulate_keystrokes("secondary-f");
        cookies_editor.update_in(cx, |cookies_editor, window, cx| {
            assert!(cookies_editor.filter_editor.read(cx).is_focused(window));
        });
        cx.simulate_input("LANG");
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &[
                "api.zaku.dev (1 of 2 cookies): lang",
                "zaku.dev (1 cookie): lang"
            ]
        );

        project.update(cx, |project, cx| {
            project.cookie_store().update(cx, |cookie_store, cx| {
                cookie_store.store_response_cookies(
                    ["lang=fr; Path=/"],
                    &Url::parse("https://docs.zaku.dev/").unwrap(),
                    cx,
                );
                cookie_store.store_response_cookies(
                    ["token=server; Path=/"],
                    &Url::parse("https://api.zaku.dev/").unwrap(),
                    cx,
                );
            });
        });
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &[
                "api.zaku.dev (1 of 3 cookies): lang",
                "zaku.dev (1 cookie): lang",
                "docs.zaku.dev (1 cookie): lang"
            ]
        );

        cx.simulate_keystrokes("secondary-f");
        cx.simulate_input("api");
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &["api.zaku.dev (3 cookies): session, lang, token"]
        );

        cx.simulate_keystrokes("secondary-f");
        cx.simulate_input("theme");
        cookies_editor.read_with(cx, |cookies_editor, cx| {
            assert_eq!(cookies_editor.filter_editor.read(cx).text(cx), "theme");
            assert!(cookies_editor.has_cookies);
        });
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            Vec::<String>::new()
        );

        cx.simulate_keystrokes("secondary-f backspace");
        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &[
                "api.zaku.dev (3 cookies): session, lang, token",
                "zaku.dev (1 cookie): lang",
                "docs.zaku.dev (1 cookie): lang"
            ]
        );
    }

    #[gpui::test]
    async fn test_deserialize(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let temp_fs = TempFs::new(cx.executor());
        let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
        init_test(app_state, cx);

        temp_fs.insert_tree(path!("project"), json!({}));

        let project_path = temp_fs.path().join(path!("project"));
        let project = Project::test_new(temp_fs, &project_path, cx).await;
        project.update(cx, |project, cx| {
            project.cookie_store().update(cx, |cookie_store, cx| {
                cookie_store.store_response_cookies(
                    ["session=server; Path=/"],
                    &Url::parse("https://api.zaku.dev/session").unwrap(),
                    cx,
                );
            });
        });
        let (workspace, cx) = build_workspace(&project, cx);
        let workspace_db = cx.update(|_, cx| WorkspaceDb::global(cx));
        let cookies_editor_db = cx.update(|_, cx| CookiesEditorDb::global(cx));
        let workspace_id = workspace_db.next_id().await.unwrap();
        let item_id: ItemId = 1;

        cookies_editor_db
            .save_cookies_editor(item_id, workspace_id)
            .await
            .unwrap();

        let weak_workspace = workspace.downgrade();
        let cookies_editor = workspace
            .update_in(cx, |_, window, cx| {
                CookiesEditor::deserialize(
                    project.clone(),
                    weak_workspace.clone(),
                    workspace_id,
                    item_id,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(
            visible_entries_as_strings(&cookies_editor, cx),
            &["api.zaku.dev (1 cookie): session"]
        );
    }
}
