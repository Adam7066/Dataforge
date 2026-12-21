//! The menu bar. Each item names an action the views already handle, so the
//! OS shows its shortcut next to it and greys it out where it does not apply
//! (query items outside a query tab, for example).

use gpui_kit::base::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::*;

use crate::query_view::{CancelQuery, RunAll, RunStatement, SaveQuery};
use crate::settings::{ResetZoom, ZoomIn, ZoomOut};
use crate::workspace::{
    self, CloseTab, NewConnection, NewFolder, NewQuery, ShowHistory, ShowPalette, ShowSettings,
    ToggleInspector, ToggleNavigator,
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
            MenuItem::action("設定…", ShowSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("服務", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("隱藏 Dataforge", Hide),
            MenuItem::action("隱藏其他", HideOthers),
            MenuItem::action("全部顯示", ShowAll),
            MenuItem::separator(),
            MenuItem::action("結束 Dataforge", Quit),
        ]),
        Menu::new("檔案").items([
            MenuItem::action("新增連線…", NewConnection),
            MenuItem::action("新增資料夾…", NewFolder),
            MenuItem::action("新查詢", NewQuery),
            MenuItem::separator(),
            MenuItem::action("儲存查詢", SaveQuery),
            MenuItem::separator(),
            MenuItem::action("關閉分頁", CloseTab),
        ]),
        Menu::new("編輯").items([
            MenuItem::os_action("復原", Undo, OsAction::Undo),
            MenuItem::os_action("重做", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("剪下", Cut, OsAction::Cut),
            MenuItem::os_action("拷貝", Copy, OsAction::Copy),
            MenuItem::os_action("貼上", Paste, OsAction::Paste),
            MenuItem::os_action("全選", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("檢視").items([
            MenuItem::action("指令面板…", ShowPalette),
            MenuItem::action("查詢歷史", ShowHistory),
            MenuItem::separator(),
            MenuItem::action("切換左欄", ToggleNavigator),
            MenuItem::action("切換右欄", ToggleInspector),
            MenuItem::separator(),
            MenuItem::action("實際大小", ResetZoom),
            MenuItem::action("放大", ZoomIn),
            MenuItem::action("縮小", ZoomOut),
        ]),
        Menu::new("查詢").items([
            MenuItem::action("執行語句", RunStatement),
            MenuItem::action("執行全部", RunAll),
            MenuItem::action("停止", CancelQuery),
        ]),
    ]);
}
