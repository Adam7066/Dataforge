//! The menu bar. Each item names an action the views already handle, so the
//! OS shows its shortcut next to it and greys it out where it does not apply
//! (query items outside a query tab, for example).

use gpui_kit::base::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::*;
use rust_i18n::t;

use crate::query_view::{CancelQuery, RunAll, RunStatement, SaveQuery};
use crate::settings::{ResetZoom, ZoomIn, ZoomOut};
use crate::workspace::{
    self, CloseTab, NewConnection, NewFolder, NewQuery, ShowAbout, ShowHistory, ShowPalette,
    ShowSettings, ToggleInspector, ToggleNavigator,
};

actions!(dataforge, [Quit, Hide, HideOthers, ShowAll]);

pub fn init(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| workspace::request_quit(cx));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.bind_keys([KeyBinding::new(shortcut!("q"), Quit, None)]);
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
    ]);

    cx.set_menus([
        Menu::new("Dataforge").items([
            MenuItem::action(t!("app_menu.about"), ShowAbout),
            MenuItem::separator(),
            MenuItem::action(t!("app_menu.settings"), ShowSettings),
            MenuItem::separator(),
            MenuItem::os_submenu(t!("app_menu.services"), SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(t!("app_menu.hide"), Hide),
            MenuItem::action(t!("app_menu.hide_others"), HideOthers),
            MenuItem::action(t!("app_menu.show_all"), ShowAll),
            MenuItem::separator(),
            MenuItem::action(t!("app_menu.quit"), Quit),
        ]),
        Menu::new(t!("app_menu.file.menu")).items([
            MenuItem::action(t!("app_menu.file.new_connection"), NewConnection),
            MenuItem::action(t!("app_menu.file.new_folder"), NewFolder),
            MenuItem::action(t!("app_menu.file.new_query"), NewQuery),
            MenuItem::separator(),
            MenuItem::action(t!("app_menu.file.save_query"), SaveQuery),
            MenuItem::separator(),
            MenuItem::action(t!("app_menu.file.close_tab"), CloseTab),
        ]),
        Menu::new(t!("app_menu.edit.menu")).items([
            MenuItem::os_action(t!("app_menu.edit.undo"), Undo, OsAction::Undo),
            MenuItem::os_action(t!("app_menu.edit.redo"), Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action(t!("app_menu.edit.cut"), Cut, OsAction::Cut),
            MenuItem::os_action(t!("app_menu.edit.copy"), Copy, OsAction::Copy),
            MenuItem::os_action(t!("app_menu.edit.paste"), Paste, OsAction::Paste),
            MenuItem::os_action(
                t!("app_menu.edit.select_all"),
                SelectAll,
                OsAction::SelectAll,
            ),
        ]),
        Menu::new(t!("app_menu.view.menu")).items([
            MenuItem::action(t!("app_menu.view.command_palette"), ShowPalette),
            MenuItem::action(t!("app_menu.view.query_history"), ShowHistory),
            MenuItem::separator(),
            MenuItem::action(t!("app_menu.view.toggle_navigator"), ToggleNavigator),
            MenuItem::action(t!("app_menu.view.toggle_inspector"), ToggleInspector),
            MenuItem::separator(),
            MenuItem::action(t!("app_menu.view.actual_size"), ResetZoom),
            MenuItem::action(t!("app_menu.view.zoom_in"), ZoomIn),
            MenuItem::action(t!("app_menu.view.zoom_out"), ZoomOut),
        ]),
        Menu::new(t!("app_menu.query.menu")).items([
            MenuItem::action(t!("app_menu.query.run_statement"), RunStatement),
            MenuItem::action(t!("app_menu.query.run_all"), RunAll),
            MenuItem::action(t!("app_menu.query.stop"), CancelQuery),
        ]),
    ]);
}
