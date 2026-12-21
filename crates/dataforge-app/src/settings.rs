//! App-wide preferences, kept in the local store and held as a global so any
//! view reads them without a handle. Changes apply at once: the theme and
//! fonts switch, the next query uses the new row limit and time limit, the
//! next history entry trims to the new count, the next table tab opens at
//! the new page size.

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dataforge_store::Store;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Theme, ThemeMode, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState},
    setting::{SettingField, SettingGroup, SettingItem, SettingPage, Settings as SettingsPanel},
};
use gpui_kit::*;
use rust_i18n::t;
use serde::{Deserialize, Serialize};

use crate::language::Language;

use crate::result_grid::group_digits;
use crate::table_view::{DEFAULT_PAGE_SIZE, PAGE_SIZES};

/// Store key for the settings.
const KEY: &str = "settings";

actions!(settings, [ZoomIn, ZoomOut, ResetZoom]);

/// Row limits a query result can be set to.
const ROW_LIMITS: [usize; 4] = [1_000, 10_000, 50_000, 100_000];
/// History entry counts that can be kept.
const HISTORY_LIMITS: [usize; 4] = [1_000, 5_000, 10_000, 50_000];
/// Interface scales, in percent of the theme's base font size, which text,
/// spacing and controls all scale with.
const INTERFACE_SCALES: [u16; 6] = [80, 90, 100, 110, 125, 150];
/// The theme's base font size, the interface at 100%.
const BASE_FONT_SIZE: f32 = 16.;
/// Font sizes of the SQL editor, in pixels.
const EDITOR_FONT_SIZES: [u16; 8] = [11, 12, 13, 14, 15, 16, 18, 20];
/// Time limits, in seconds, of a statement in a query tab.
const QUERY_TIMEOUTS: [Option<u64>; 6] =
    [None, Some(30), Some(60), Some(300), Some(900), Some(3600)];
/// Time limits, in seconds, of loading a table tab's page or row count.
const TABLE_TIMEOUTS: [Option<u64>; 5] = [Some(10), Some(30), Some(60), Some(300), None];

/// Light or dark, or whichever the system uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    fn title(self) -> SharedString {
        match self {
            Appearance::System => t!("settings.appearance.system").into(),
            Appearance::Light => t!("settings.appearance.light").into(),
            Appearance::Dark => t!("settings.appearance.dark").into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `None` until chosen here; earlier versions kept a dark switch in the
    /// window layout, which decides it until then.
    pub appearance: Option<Appearance>,
    /// The interface language; a change applies on the next launch.
    pub language: Language,
    /// Rows kept per query result; the server is stopped past this.
    pub row_limit: usize,
    /// History entries kept; older ones go when new ones arrive.
    pub history_limit: usize,
    /// The interface's scale in percent: text, spacing and controls together.
    pub interface_scale: u16,
    /// The monospace family of the editor and the result cells; `None` for
    /// the theme's.
    pub editor_font_family: Option<String>,
    /// The SQL editor's font size in pixels.
    pub editor_font_size: u16,
    /// Seconds a statement in a query tab may run; `None` for no limit.
    pub query_timeout_secs: Option<u64>,
    /// Seconds loading a table tab's page or row count may take; `None` for
    /// no limit.
    pub table_timeout_secs: Option<u64>,
    /// Rows per page of a new table tab. `None` until chosen here; earlier
    /// versions kept the last one picked in a table tab, which decides it
    /// until then.
    pub table_page_size: Option<u64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: None,
            language: Language::default(),
            row_limit: 10_000,
            history_limit: 5_000,
            interface_scale: 100,
            editor_font_family: None,
            editor_font_size: 13,
            query_timeout_secs: None,
            table_timeout_secs: Some(60),
            table_page_size: None,
        }
    }
}

impl Settings {
    pub fn query_timeout(&self) -> Option<Duration> {
        self.query_timeout_secs.map(Duration::from_secs)
    }

    pub fn table_timeout(&self) -> Option<Duration> {
        self.table_timeout_secs.map(Duration::from_secs)
    }

    pub fn page_size(&self) -> u64 {
        self.table_page_size.unwrap_or(DEFAULT_PAGE_SIZE)
    }
}

impl Global for Settings {}

/// The theme's own monospace family, taken before a chosen one replaces it,
/// to go back to.
struct ThemeMonoFont(SharedString);

impl Global for ThemeMonoFont {}

/// Where the settings are saved, for changes made outside the settings
/// dialog, such as zooming from the keyboard.
struct SettingsStore(Arc<Mutex<Store>>);

impl Global for SettingsStore {}

/// Bind the zoom shortcuts. They work in any window and any dialog.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(shortcut!("="), ZoomIn, None),
        KeyBinding::new(shortcut!("+"), ZoomIn, None),
        KeyBinding::new(shortcut!("-"), ZoomOut, None),
        KeyBinding::new(shortcut!("0"), ResetZoom, None),
    ]);
    cx.on_action(|_: &ZoomIn, cx| zoom(Zoom::In, cx));
    cx.on_action(|_: &ZoomOut, cx| zoom(Zoom::Out, cx));
    cx.on_action(|_: &ResetZoom, cx| zoom(Zoom::Reset, cx));
}

#[derive(Clone, Copy)]
enum Zoom {
    In,
    Out,
    Reset,
}

/// The scale a zoom step lands on from `current`: the next choice up or
/// down, staying put at either end.
fn zoomed(current: u16, step: Zoom) -> u16 {
    match step {
        Zoom::In => INTERFACE_SCALES
            .iter()
            .copied()
            .find(|scale| *scale > current)
            .unwrap_or(current),
        Zoom::Out => INTERFACE_SCALES
            .iter()
            .rev()
            .copied()
            .find(|scale| *scale < current)
            .unwrap_or(current),
        Zoom::Reset => Settings::default().interface_scale,
    }
}

fn zoom(step: Zoom, cx: &mut App) {
    let mut settings = get(cx);
    let scale = zoomed(settings.interface_scale, step);
    if scale == settings.interface_scale {
        return;
    }
    let Some(store) = cx
        .try_global::<SettingsStore>()
        .map(|store| store.0.clone())
    else {
        return;
    };
    settings.interface_scale = scale;
    set(settings, store, cx);
    apply_theme(None, cx);
}

/// The font families installed, listed when the settings first open.
struct FontFamilies(Vec<SharedString>);

impl Global for FontFamilies {}

/// Read the settings from `store` into the global.
pub fn load(store: &Arc<Mutex<Store>>, cx: &mut App) {
    cx.set_global(SettingsStore(store.clone()));
    let settings = match store.lock().unwrap().get_value(KEY) {
        Ok(Some(json)) => serde_json::from_str(&json).unwrap_or_else(|err| {
            tracing::warn!("ignoring unreadable {KEY}: {err}");
            Settings::default()
        }),
        Ok(None) => Settings::default(),
        Err(err) => {
            tracing::error!("reading {KEY}: {err}");
            Settings::default()
        }
    };
    cx.set_global(settings);
}

/// The language saved in `store`, read before the first window so that all
/// text is made in it.
pub fn saved_language(store: &Store) -> Language {
    store
        .get_value(KEY)
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str::<Settings>(&json).ok())
        .map(|settings| settings.language)
        .unwrap_or_default()
}

pub fn get(cx: &App) -> Settings {
    cx.try_global::<Settings>().cloned().unwrap_or_default()
}

/// The appearance in effect: the chosen one, or following the system.
pub fn appearance(cx: &App) -> Appearance {
    get(cx).appearance.unwrap_or_default()
}

/// Carry over what earlier versions kept in the window layout, the dark
/// switch and the last page size, to settings that have not chosen their
/// own, and save them: the layout no longer keeps either.
pub fn migrate(store: &Arc<Mutex<Store>>, was_dark: bool, page_size: Option<u64>, cx: &mut App) {
    let mut settings = get(cx);
    let mut changed = false;
    if settings.appearance.is_none() {
        settings.appearance = Some(if was_dark {
            Appearance::Dark
        } else {
            Appearance::System
        });
        changed = true;
    }
    if settings.table_page_size.is_none() {
        settings.table_page_size = Some(page_size.unwrap_or(DEFAULT_PAGE_SIZE));
        changed = true;
    }
    if changed {
        set(settings, store.clone(), cx);
    }
}

/// Switch the theme to the appearance setting, or to the window's current
/// appearance when it follows the system, and set the chosen fonts on it.
/// Switching reloads the theme, which puts its own fonts back.
pub fn apply_theme(window: Option<&mut Window>, cx: &mut App) {
    match appearance(cx) {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    if !cx.has_global::<ThemeMonoFont>() {
        let family = cx.theme().mono_font_family.clone();
        cx.set_global(ThemeMonoFont(family));
    }
    let settings = get(cx);
    // A family that is not installed would stop the app on the first line
    // drawn in it; one removed since it was chosen falls back to the theme's.
    let family = match settings.editor_font_family {
        Some(family) if font_installed(&family, cx) => SharedString::from(family),
        Some(family) => {
            tracing::warn!("font {family:?} is not installed, using the theme's");
            cx.global::<ThemeMonoFont>().0.clone()
        }
        None => cx.global::<ThemeMonoFont>().0.clone(),
    };
    Theme::update(cx, |theme| {
        theme.font_size = px(BASE_FONT_SIZE * f32::from(settings.interface_scale) / 100.);
        theme.mono_font_size = px(f32::from(settings.editor_font_size));
        theme.mono_font_family = family;
    });
}

/// A family that is not installed resolves to the same fallback font as one
/// that cannot exist. The one family that is that fallback is looked up in
/// the full list, which is slow but only reached for it and for missing ones.
fn font_installed(family: &str, cx: &App) -> bool {
    let text_system = cx.text_system();
    let resolved = text_system.resolve_font(&font(family));
    resolved != text_system.resolve_font(&font("dataforge-font-that-is-not-installed"))
        || text_system
            .all_font_names()
            .iter()
            .any(|name| name == family)
}

/// The installed font families, listed once: listing takes a moment.
fn font_families(cx: &mut App) -> Vec<SharedString> {
    if let Some(families) = cx.try_global::<FontFamilies>() {
        return families.0.clone();
    }
    let families: Vec<SharedString> = cx
        .text_system()
        .all_font_names()
        .into_iter()
        // Names starting with a dot are the system's private fonts.
        .filter(|name| !name.starts_with('.'))
        .map(SharedString::from)
        .collect();
    cx.set_global(FontFamilies(families.clone()));
    families
}

/// Make `settings` current and write them off the UI thread.
fn set(settings: Settings, store: Arc<Mutex<Store>>, cx: &mut App) {
    let json = serde_json::to_string(&settings);
    cx.set_global(settings);
    cx.background_spawn(async move {
        let written = json.map_err(|err| err.to_string()).and_then(|json| {
            store
                .lock()
                .unwrap()
                .set_value(KEY, &json)
                .map_err(|err| err.to_string())
        });
        if let Err(err) = written {
            tracing::error!("saving {KEY}: {err}");
        }
    })
    .detach();
}

fn timeout_title(secs: Option<u64>) -> SharedString {
    match secs {
        None => t!("settings.time.unlimited").into(),
        Some(3600) => t!("settings.time.hour").into(),
        Some(secs) if secs >= 3600 && secs % 3600 == 0 => {
            t!("settings.time.hours", count = secs / 3600).into()
        }
        Some(60) => t!("settings.time.minute").into(),
        Some(secs) if secs >= 60 && secs % 60 == 0 => {
            t!("settings.time.minutes", count = secs / 60).into()
        }
        Some(secs) => t!("settings.time.seconds", count = secs).into(),
    }
}

/// A count of rows; the choices are all more than one.
fn rows_title(value: u64) -> SharedString {
    t!("settings.rows", count = group_digits(value)).into()
}

/// A count of history entries; the choices are all more than one.
fn entries_title(value: u64) -> SharedString {
    t!("settings.entries", count = group_digits(value)).into()
}

fn scale_title(scale: u16) -> SharedString {
    if scale == Settings::default().interface_scale {
        t!("settings.default_choice", value = format!("{scale}%")).into()
    } else {
        format!("{scale}%").into()
    }
}

fn font_size_title(size: u16, default: u16) -> SharedString {
    if size == default {
        t!("settings.default_choice", value = format!("{size} px")).into()
    } else {
        format!("{size} px").into()
    }
}

/// A setting picked from `choices`, shown by `title`. A value saved by an
/// older or newer version that is not a choice is offered as well. `then`
/// runs after a pick is saved, to apply it.
struct Choice<T> {
    choices: Vec<T>,
    title: fn(T) -> SharedString,
    read: fn(&Settings) -> T,
    write: fn(&mut Settings, T),
    then: Option<fn(&mut App)>,
}

impl<T: Copy + PartialEq + 'static> Choice<T> {
    fn new(
        choices: &[T],
        title: fn(T) -> SharedString,
        read: fn(&Settings) -> T,
        write: fn(&mut Settings, T),
    ) -> Self {
        Self {
            choices: choices.to_vec(),
            title,
            read,
            write,
            then: None,
        }
    }

    fn then(mut self, apply: fn(&mut App)) -> Self {
        self.then = Some(apply);
        self
    }

    /// The field, its options keyed by position in the choices.
    fn field(self, store: &Arc<Mutex<Store>>, cx: &App) -> SettingField<SharedString> {
        let Self {
            mut choices,
            title,
            read,
            write,
            then,
        } = self;
        let default = read(&Settings::default());
        let current = read(&get(cx));
        if !choices.contains(&current) {
            choices.push(current);
        }
        let key = |choices: &[T], value: T| -> SharedString {
            choices
                .iter()
                .position(|choice| *choice == value)
                .unwrap_or_default()
                .to_string()
                .into()
        };
        let options = choices
            .iter()
            .enumerate()
            .map(|(ix, choice)| (ix.to_string().into(), title(*choice)))
            .collect();
        let default_key = key(&choices, default);
        let choices: Rc<[T]> = choices.into();
        let store = store.clone();
        SettingField::dropdown(
            options,
            {
                let choices = choices.clone();
                move |cx| key(&choices, read(&get(cx)))
            },
            move |picked, cx| {
                let Some(value) = picked.parse::<usize>().ok().and_then(|ix| choices.get(ix))
                else {
                    return;
                };
                let mut settings = get(cx);
                write(&mut settings, *value);
                set(settings, store.clone(), cx);
                if let Some(apply) = then {
                    apply(cx);
                }
            },
        )
        .default_value(default_key)
    }
}

fn apply_theme_everywhere(cx: &mut App) {
    apply_theme(None, cx);
}

/// One choice of monospace family; `None` is the theme's own.
#[derive(Clone)]
struct FontChoice {
    family: Option<SharedString>,
    title: SharedString,
}

impl SelectItem for FontChoice {
    type Value = Option<SharedString>;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &Option<SharedString> {
        &self.family
    }
}

type FontSelect = SelectState<SearchableVec<FontChoice>>;

/// The settings dialog's content.
pub struct SettingsView {
    store: Arc<Mutex<Store>>,
    font: Entity<FontSelect>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    fn new(store: Arc<Mutex<Store>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let chosen = get(cx).editor_font_family.map(SharedString::from);
        let mut choices = vec![FontChoice {
            family: None,
            title: t!("settings.font.default").into(),
        }];
        let families = font_families(cx);
        if let Some(chosen) = chosen.as_ref().filter(|chosen| !families.contains(chosen)) {
            choices.push(FontChoice {
                family: Some(chosen.clone()),
                title: t!("settings.font.not_installed", family = chosen).into(),
            });
        }
        choices.extend(families.into_iter().map(|family| FontChoice {
            family: Some(family.clone()),
            title: family,
        }));
        let selected = choices
            .iter()
            .position(|choice| choice.family == chosen)
            .map(IndexPath::new);
        let font = cx.new(|cx| {
            SelectState::new(SearchableVec::new(choices), selected, window, cx).searchable(true)
        });
        let font_store = store.clone();
        let picked = cx.subscribe(&font, move |_, _, event: &SelectEvent<_>, cx| {
            if let SelectEvent::Confirm(Some(family)) = event {
                let mut settings = get(cx);
                settings.editor_font_family = family.as_ref().map(ToString::to_string);
                set(settings, font_store.clone(), cx);
                apply_theme(None, cx);
            }
        });
        Self {
            store,
            font,
            _subscriptions: vec![picked],
        }
    }

    fn appearance_page(&self, cx: &App) -> SettingPage {
        let store = &self.store;
        SettingPage::new(t!("settings.appearance.page"))
            .icon(IconName::Palette)
            .group(
                SettingGroup::new()
                    .item(SettingItem::new(
                        t!("settings.appearance.title"),
                        Choice::new(
                            &Appearance::ALL,
                            Appearance::title,
                            |settings| settings.appearance.unwrap_or_default(),
                            |settings, appearance| settings.appearance = Some(appearance),
                        )
                        .then(apply_theme_everywhere)
                        .field(store, cx),
                    ))
                    .item(
                        SettingItem::new(
                            t!("settings.language.title"),
                            Choice::new(
                                &Language::ALL,
                                Language::title,
                                |settings| settings.language,
                                |settings, language| settings.language = language,
                            )
                            .field(store, cx),
                        )
                        .description(SharedString::from(t!("settings.language.description"))),
                    )
                    .item(
                        SettingItem::new(
                            t!("settings.scale.title"),
                            Choice::new(
                                &INTERFACE_SCALES,
                                scale_title,
                                |settings| settings.interface_scale,
                                |settings, scale| settings.interface_scale = scale,
                            )
                            .then(apply_theme_everywhere)
                            .field(store, cx),
                        )
                        .description(SharedString::from(t!("settings.scale.description"))),
                    ),
            )
    }

    fn editor_page(&self, cx: &App) -> SettingPage {
        let font = self.font.clone();
        let reset_font = self.font.clone();
        let store = self.store.clone();
        SettingPage::new(t!("settings.editor.page"))
            .icon(IconName::ALargeSmall)
            .group(
                SettingGroup::new()
                    .item(
                        SettingItem::new(
                            t!("settings.font.title"),
                            SettingField::render(move |_, _, _| {
                                Select::new(&font)
                                    .w_48()
                                    .search_placeholder(t!("settings.font.search"))
                                    .menu_width(rems(16.))
                            })
                            .on_reset(
                                |cx| get(cx).editor_font_family.is_some(),
                                move |window, cx| {
                                    let mut settings = get(cx);
                                    settings.editor_font_family = None;
                                    set(settings, store.clone(), cx);
                                    apply_theme(None, cx);
                                    reset_font.update(cx, |font, cx| {
                                        font.set_selected_index(Some(IndexPath::new(0)), window, cx)
                                    });
                                },
                            ),
                        )
                        .description(SharedString::from(t!("settings.font.description"))),
                    )
                    .item(SettingItem::new(
                        t!("settings.font_size.title"),
                        Choice::new(
                            &EDITOR_FONT_SIZES,
                            |size| font_size_title(size, Settings::default().editor_font_size),
                            |settings| settings.editor_font_size,
                            |settings, size| settings.editor_font_size = size,
                        )
                        .then(apply_theme_everywhere)
                        .field(&self.store, cx),
                    )),
            )
    }

    fn query_page(&self, cx: &App) -> SettingPage {
        let store = &self.store;
        SettingPage::new(t!("settings.query.page"))
            .icon(IconName::SquareTerminal)
            .group(
                SettingGroup::new()
                    .item(
                        SettingItem::new(
                            t!("settings.row_limit.title"),
                            Choice::new(
                                &ROW_LIMITS,
                                |limit| rows_title(limit as u64),
                                |settings| settings.row_limit,
                                |settings, limit| settings.row_limit = limit,
                            )
                            .field(store, cx),
                        )
                        .description(SharedString::from(t!("settings.row_limit.description"))),
                    )
                    .item(
                        SettingItem::new(
                            t!("settings.query_timeout.title"),
                            Choice::new(
                                &QUERY_TIMEOUTS,
                                timeout_title,
                                |settings| settings.query_timeout_secs,
                                |settings, secs| settings.query_timeout_secs = secs,
                            )
                            .field(store, cx),
                        )
                        .description(SharedString::from(t!("settings.query_timeout.description"))),
                    )
                    .item(
                        SettingItem::new(
                            t!("settings.history_limit.title"),
                            Choice::new(
                                &HISTORY_LIMITS,
                                |limit| entries_title(limit as u64),
                                |settings| settings.history_limit,
                                |settings, limit| settings.history_limit = limit,
                            )
                            .field(store, cx),
                        )
                        .description(SharedString::from(t!("settings.history_limit.description"))),
                    ),
            )
    }

    fn table_page(&self, cx: &App) -> SettingPage {
        let store = &self.store;
        SettingPage::new(t!("settings.table.page"))
            .icon(IconName::Table)
            .group(
                SettingGroup::new()
                    .item(
                        SettingItem::new(
                            t!("settings.page_size.title"),
                            Choice::new(
                                &PAGE_SIZES,
                                rows_title,
                                Settings::page_size,
                                |settings, size| settings.table_page_size = Some(size),
                            )
                            .field(store, cx),
                        )
                        .description(SharedString::from(t!("settings.page_size.description"))),
                    )
                    .item(
                        SettingItem::new(
                            t!("settings.table_timeout.title"),
                            Choice::new(
                                &TABLE_TIMEOUTS,
                                timeout_title,
                                |settings| settings.table_timeout_secs,
                                |settings, secs| settings.table_timeout_secs = secs,
                            )
                            .field(store, cx),
                        )
                        .description(SharedString::from(t!("settings.table_timeout.description"))),
                    ),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Shorter in a short window, leaving room for the dialog's title,
        // footer and margins, which grow with the interface scale too.
        let rem = window.rem_size();
        let height = (rem * 28.).min(window.viewport_size().height - rem * 12.);
        div().h(height.max(rem * 12.)).child(
            SettingsPanel::new("settings")
                .searchable(false)
                .sidebar_width(window.rem_size() * 10.)
                .page(self.appearance_page(cx))
                .page(self.editor_page(cx))
                .page(self.query_page(cx))
                .page(self.table_page(cx)),
        )
    }
}

/// Open the settings dialog.
pub fn open(store: Arc<Mutex<Store>>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| SettingsView::new(store, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        let rem = window.rem_size();
        let width = (rem * 46.).min(window.viewport_size().width - rem * 2.);
        dialog
            .title(t!("settings.title"))
            .w(width)
            .child(view.clone())
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("settings-about")
                            .ghost()
                            .label(t!("settings.about"))
                            .on_click(|_, window, cx| crate::about::open(window, cx)),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("settings-done")
                            .primary()
                            .label(t!("settings.done"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Appearance, DEFAULT_PAGE_SIZE, Settings, Zoom, timeout_title, zoomed};

    #[test]
    fn settings_saved_by_an_earlier_version_keep_their_values_and_default_the_rest() {
        let settings: Settings =
            serde_json::from_str(r#"{"appearance":"dark","row_limit":50000,"history_limit":1000}"#)
                .unwrap();
        assert_eq!(settings.appearance, Some(Appearance::Dark));
        assert_eq!(settings.row_limit, 50_000);
        assert_eq!(settings.query_timeout(), None);
        assert_eq!(settings.table_timeout(), Some(Duration::from_secs(60)));
        assert_eq!(settings.table_page_size, None);
        assert_eq!(settings.page_size(), DEFAULT_PAGE_SIZE);
        assert_eq!(settings.editor_font_family, None);
    }

    #[test]
    fn no_time_limit_round_trips() {
        let settings = Settings {
            table_timeout_secs: None,
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let read: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(read.table_timeout(), None);
    }

    #[test]
    fn zooming_steps_through_the_scales_and_stops_at_either_end() {
        assert_eq!(zoomed(100, Zoom::In), 110);
        assert_eq!(zoomed(110, Zoom::Out), 100);
        assert_eq!(zoomed(150, Zoom::In), 150);
        assert_eq!(zoomed(80, Zoom::Out), 80);
        assert_eq!(zoomed(125, Zoom::Reset), 100);
        // A scale saved by another version steps to its neighbors.
        assert_eq!(zoomed(105, Zoom::In), 110);
        assert_eq!(zoomed(105, Zoom::Out), 100);
    }

    #[test]
    fn time_limits_read_in_their_largest_whole_unit() {
        // Tests run in the default locale, English.
        assert_eq!(timeout_title(None), "No limit");
        assert_eq!(timeout_title(Some(30)), "30 seconds");
        assert_eq!(timeout_title(Some(60)), "1 minute");
        assert_eq!(timeout_title(Some(90)), "90 seconds");
        assert_eq!(timeout_title(Some(300)), "5 minutes");
        assert_eq!(timeout_title(Some(3600)), "1 hour");
        assert_eq!(timeout_title(Some(7200)), "2 hours");
    }
}
