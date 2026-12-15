use futures::FutureExt;
use gpui::{Action, AnyWindowHandle, NoAction, TestAppContext, Unbind};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};

use fs::{Fs, TempFs};
use settings::watch_config_file;
use theme::LoadThemes;
use workspace::{AppState, Root, Workspace, WorkspaceDb};
use zaku::{handle_keymap_file_changes, handle_settings_file_changes};

gpui::actions!(test_only, [ActionA, ActionB]);

fn init_test(app_state: Arc<AppState>, cx: &mut TestAppContext) {
    cx.update(|cx| {
        settings::init(cx);
        settings::log_settings::init(cx);
        theme::init(LoadThemes::JustBase, cx);
        workspace::init(app_state, cx);
        project_panel::init(cx);
        editor::init(cx);
        request_editor::init(cx);
        response_panel::init(cx);
    });
}

fn action_namespace(action_name: &str) -> &str {
    action_name
        .rsplit_once("::")
        .map_or("", |(namespace, _)| namespace)
}

#[cfg(test)]
#[track_caller]
fn assert_key_bindings_for(
    window: AnyWindowHandle,
    cx: &TestAppContext,
    actions: Vec<(&'static str, &dyn Action)>,
    line: u32,
) {
    let available_actions = cx
        .update(|cx| window.update(cx, |_, window, cx| window.available_actions(cx)))
        .unwrap();

    for (key, action) in actions {
        let bindings = cx
            .update(|cx| window.update(cx, |_, window, _| window.bindings_for_action(action)))
            .unwrap();

        assert!(
            available_actions
                .iter()
                .any(|bound_action| bound_action.partial_eq(action)),
            "On {} Failed to find {}",
            line,
            action.name(),
        );
        assert!(
            bindings.into_iter().any(|binding| binding
                .keystrokes()
                .iter()
                .any(|keystroke| keystroke.key() == key)),
            "On {} Failed to find {} with key binding {}",
            line,
            action.name(),
            key,
        );
    }
}

#[cfg(test)]
fn has_key_binding(
    window: AnyWindowHandle,
    cx: &TestAppContext,
    key: &str,
    action: &dyn Action,
) -> bool {
    let bindings = cx
        .update(|cx| window.update(cx, |_, window, _| window.bindings_for_action(action)))
        .unwrap();

    bindings.iter().any(|binding| {
        binding
            .keystrokes()
            .iter()
            .any(|keystroke| keystroke.key() == key)
    })
}

async fn wait_until(cx: &TestAppContext, condition: impl Fn(&TestAppContext) -> bool) {
    let timeout = cx.background_executor.timer(Duration::from_secs(2)).fuse();
    futures::pin_mut!(timeout);

    while !condition(cx) {
        futures::select_biased! {
            () = cx.background_executor.timer(Duration::from_millis(10)).fuse() => {}
            () = timeout => panic!("timed out waiting for polled condition"),
        }
    }
}

#[gpui::test]
async fn test_basic_keymap(cx: &mut TestAppContext) {
    cx.executor().allow_parking();

    let temp_fs = TempFs::new(cx.executor());
    let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
    init_test(app_state.clone(), cx);

    let workspace_db = cx.update(|cx| WorkspaceDb::global(cx));
    let workspace_id = workspace_db.next_id().await.unwrap();
    let window = cx.add_window(move |window, cx| {
        Root::new(Workspace::create(workspace_id, app_state, window, cx))
    });
    let workspace = window
        .read_with(cx, |root, _| root.workspace().clone())
        .unwrap();

    let settings_path = PathBuf::from("settings.jsonc");
    let keymap_path = PathBuf::from("keymap.jsonc");

    temp_fs.write(&settings_path, br"{}").await.unwrap();
    temp_fs
        .write(
            &keymap_path,
            br#"[{"bindings":{"backspace":"test_only::ActionA"}}]"#,
        )
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let (settings_rx, settings_watcher) = watch_config_file(
        &cx.background_executor,
        temp_fs.clone(),
        settings_path.clone(),
    );
    let (keymap_rx, keymap_watcher) = watch_config_file(
        &cx.background_executor,
        temp_fs.clone(),
        keymap_path.clone(),
    );
    cx.update(|cx| {
        handle_settings_file_changes(settings_rx, settings_watcher, cx);
        handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
    });
    window
        .update(cx, |_, _, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.register_action(|_, _: &ActionA, _, _| {});
                workspace.register_action(|_, _: &ActionB, _, _| {});
                cx.notify();
            });
        })
        .unwrap();
    cx.executor().run_until_parked();

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![
            ("backspace", &ActionA),
            ("b", &actions::workspace::ToggleLeftDock),
        ],
        line!(),
    );

    temp_fs
        .write(
            &keymap_path,
            br#"[{"bindings":{"backspace":"test_only::ActionB"}}]"#,
        )
        .await
        .unwrap();
    wait_until(cx, |cx| {
        has_key_binding(window.into(), cx, "backspace", &ActionB)
    })
    .await;

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![
            ("backspace", &ActionB),
            ("b", &actions::workspace::ToggleLeftDock),
        ],
        line!(),
    );
}

#[gpui::test]
async fn test_disabled_keymap_binding(cx: &mut TestAppContext) {
    cx.executor().allow_parking();

    let temp_fs = TempFs::new(cx.executor());
    let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
    init_test(app_state.clone(), cx);

    let workspace_db = cx.update(|cx| WorkspaceDb::global(cx));
    let workspace_id = workspace_db.next_id().await.unwrap();
    let window = cx.add_window(move |window, cx| {
        Root::new(Workspace::create(workspace_id, app_state, window, cx))
    });
    let workspace = window
        .read_with(cx, |root, _| root.workspace().clone())
        .unwrap();

    window
        .update(cx, |_, _, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.register_action(|_, _: &ActionA, _, _| {});
                workspace.register_action(|_, _: &ActionB, _, _| {});
                cx.notify();
            });
        })
        .unwrap();

    let settings_path = PathBuf::from("settings.jsonc");
    let keymap_path = PathBuf::from("keymap.jsonc");
    temp_fs.write(&settings_path, br"{}").await.unwrap();
    temp_fs
        .write(
            &keymap_path,
            br#"[{"bindings":{"backspace":"test_only::ActionA"}}]"#,
        )
        .await
        .unwrap();

    let (settings_rx, settings_watcher) = watch_config_file(
        &cx.background_executor,
        temp_fs.clone(),
        settings_path.clone(),
    );
    let (keymap_rx, keymap_watcher) = watch_config_file(
        &cx.background_executor,
        temp_fs.clone(),
        keymap_path.clone(),
    );
    cx.update(|cx| {
        handle_settings_file_changes(settings_rx, settings_watcher, cx);
        handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
    });
    cx.executor().run_until_parked();

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![
            ("backspace", &ActionA),
            ("b", &actions::workspace::ToggleLeftDock),
        ],
        line!(),
    );

    temp_fs
        .write(&keymap_path, br#"[{"bindings":{"backspace":null}}]"#)
        .await
        .unwrap();
    wait_until(cx, |cx| {
        !has_key_binding(window.into(), cx, "backspace", &ActionA)
    })
    .await;

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![("b", &actions::workspace::ToggleLeftDock)],
        line!(),
    );
}

#[gpui::test]
fn test_action_namespaces(cx: &mut TestAppContext) {
    let temp_fs = TempFs::new(cx.executor());
    let app_state = cx.update(|cx| AppState::test_new(temp_fs.clone(), None, cx));
    init_test(app_state, cx);

    cx.update(|cx| {
        let all_actions = cx.all_action_names();
        let mut actions_without_namespace = Vec::new();
        let mut all_namespaces = BTreeSet::new();
        let ignored_namespaces = BTreeSet::from([
            action_namespace(NoAction.name()),
            action_namespace(Unbind::name_for_type()),
            "test_only",
        ]);

        for &action_name in all_actions {
            let namespace = action_namespace(action_name);
            if namespace.is_empty() {
                actions_without_namespace.push(action_name);
                continue;
            }

            if !ignored_namespaces.contains(namespace) {
                all_namespaces.insert(namespace.to_string());
            }
        }

        assert_eq!(actions_without_namespace, Vec::<&str>::new());
        assert_eq!(
            all_namespaces,
            BTreeSet::from([
                "action".to_string(),
                "branch_picker".to_string(),
                "command_palette".to_string(),
                "cookies_editor".to_string(),
                "editor".to_string(),
                "environment_selector".to_string(),
                "git".to_string(),
                "menu".to_string(),
                "pane".to_string(),
                "project_config_editor".to_string(),
                "project_panel".to_string(),
                "projects".to_string(),
                "recent_projects".to_string(),
                "response_panel".to_string(),
                "search".to_string(),
                "text".to_string(),
                "theme".to_string(),
                "updater".to_string(),
                "variables_panel".to_string(),
                "welcome".to_string(),
                "workspace".to_string(),
                "zaku".to_string(),
            ])
        );
    });
}
