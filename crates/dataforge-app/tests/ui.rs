//! UI integration tests for the main window.

use std::sync::Arc;

use dataforge_app::connections::Connections;
use dataforge_app::workspace::{self, Workspace};
use dataforge_core::{ConnectionConfig, DbKind};
use dataforge_store::{MemorySecrets, Store};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, Entity, TestAppContext, WindowBounds, WindowOptions, px,
    size,
};

/// Open the workspace on an in-memory store holding `saved`.
async fn open_workspace(
    saved: &[ConnectionConfig],
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<Workspace>, Entity<Connections>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        workspace::init(cx);
    });
    let store = Store::open_in_memory().unwrap();
    for config in saved {
        store.save_connection(config).unwrap();
    }
    let connections = cx.new(|cx| Connections::new(store, Arc::new(MemorySecrets::default()), cx));
    let (handle, view) = cx
        .update({
            let connections = connections.clone();
            move |cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(1280.), px(800.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    move |window, cx| cx.new(|cx| Workspace::new(connections, window, cx)),
                )
            }
        })
        .await
        .expect("open test window");
    // Let the initial load from the store land.
    cx.run_until_parked();
    (handle, view, connections)
}

fn saved_connection(name: &str) -> ConnectionConfig {
    let mut config = ConnectionConfig::new(DbKind::Postgres);
    config.name = name.into();
    config
}

#[gpui_kit::test]
async fn column_shortcuts_keep_working_after_hiding_the_focused_column(cx: &mut TestAppContext) {
    let config = saved_connection("local");
    let row = format!("conn/{}", config.id);
    let (handle, view, _) = open_workspace(&[config], cx).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // Focus moves into the navigator's tree, the column about to be hidden.
        window.click(row.clone(), cx);
        window.press("secondary-b", cx);
        assert!(
            window
                .try_find(row.clone())
                .is_none_or(|row| !row.visible())
        );
        // Before the fix, focus vanished with the tree and this did nothing.
        window.press("secondary-alt-b", cx);
        window.press("secondary-b", cx);
        assert!(window.find(row.clone()).visible());
    })
    .unwrap();

    cx.update(|cx| {
        let workspace = view.read(cx);
        assert!(workspace.navigator_visible());
        assert!(!workspace.inspector_visible());
    });
}

#[gpui_kit::test]
async fn new_connection_is_validated_then_saved_and_listed(cx: &mut TestAppContext) {
    let (handle, _, connections) = open_workspace(&[], cx).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("new-connection", cx);
        window.render_frame(cx);
        assert!(window.find("connection-name").visible());
        // Saving with no name must keep the dialog open and save nothing.
        window.click("save-connection", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.find("connection-name").visible(),
            "dialog stays open"
        );
        window.click("connection-name", cx);
        window.input("staging", cx);
        window.click("save-connection", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let saved = cx.update(|cx| connections.read(cx).items().to_vec());
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].name, "staging");
    assert_eq!(saved[0].kind, DbKind::MySql);
    assert_eq!(saved[0].port, 3306);

    let row = format!("conn/{}", saved[0].id);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("connection-name").is_none(),
            "dialog closed"
        );
        assert!(window.find(row).visible(), "listed in the navigator");
    })
    .unwrap();
}

#[gpui_kit::test]
async fn dismissing_the_password_prompt_collapses_the_connection(cx: &mut TestAppContext) {
    let mut config = saved_connection("ask");
    config.password_mode = dataforge_core::PasswordMode::AskEveryTime;
    let row = format!("conn/{}", config.id);
    let (handle, _, _) = open_workspace(&[config], cx).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(row.clone(), cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("password-prompt-input").visible());
        assert!(
            window.try_find_by_label("Loading…").is_some(),
            "shows connecting"
        );
        window.click("password-prompt-cancel", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("password-prompt-input").is_none());
        assert!(
            window.try_find_by_label("Loading…").is_none(),
            "collapsed again"
        );
    })
    .unwrap();
}
