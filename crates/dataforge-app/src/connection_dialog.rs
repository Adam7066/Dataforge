//! The "new / edit connection" dialog.
//!
//! [`ConnectionForm`] owns the field state, validation, the connection test,
//! and saving. [`open`] puts it in a dialog whose footer calls those methods,
//! so a failed save keeps the dialog open with the user's input intact.

use std::path::{Path, PathBuf};

use dataforge_core::{
    ConnectionColor, ConnectionConfig, ConnectionId, DbKind, FolderId, PasswordMode, SslFiles,
    SslMode,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    form::{Field, Form},
    h_flex,
    input::{Input, InputEvent, InputState, MoveDown},
    list::{ListDelegate, ListItem, ListState},
    radio::RadioGroup,
    select::{Select, SelectEvent, SelectItem, SelectState},
    switch::Switch,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::connections::{Connections, PasswordChange};
use crate::navigator::color_of;
use crate::runtime;

const DIALOG_WIDTH: f32 = 560.;

/// The dialog's tabs: what every connection needs, then SSL and SSH, which
/// most leave at their defaults.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    General,
    Ssl,
    Ssh,
}

impl Section {
    const ALL: [Section; 3] = [Section::General, Section::Ssl, Section::Ssh];

    fn label(self) -> SharedString {
        match self {
            Section::General => t!("connection_dialog.section.general").into(),
            Section::Ssl => "SSL".into(),
            Section::Ssh => "SSH".into(),
        }
    }
}

enum TestStatus {
    Idle,
    Testing,
    Succeeded(SharedString),
    Failed(SharedString),
}

#[derive(Clone, Default)]
struct FieldErrors {
    name: Option<SharedString>,
    host: Option<SharedString>,
    port: Option<SharedString>,
    file: Option<SharedString>,
    client_cert: Option<SharedString>,
    client_key: Option<SharedString>,
    ssh_host: Option<SharedString>,
}

impl FieldErrors {
    /// The first tab with an error, in tab order.
    fn section(&self) -> Option<Section> {
        if self.name.is_some() || self.host.is_some() || self.port.is_some() || self.file.is_some()
        {
            Some(Section::General)
        } else if self.client_cert.is_some() || self.client_key.is_some() {
            Some(Section::Ssl)
        } else if self.ssh_host.is_some() {
            Some(Section::Ssh)
        } else {
            None
        }
    }

    fn is_empty(&self) -> bool {
        self.section().is_none()
    }
}

pub struct ConnectionForm {
    connections: Entity<Connections>,
    /// The connection being edited, or the template for a new one. Carries
    /// the id and any field the form does not show.
    base: ConnectionConfig,
    is_new: bool,
    /// The connection whose stored password stands in for an empty password
    /// field: the edited connection itself, or the original of a copy.
    password_source: Option<ConnectionId>,
    kind: DbKind,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    /// The database file, for SQLite. Kept apart from the host so switching
    /// the type back and forth loses neither.
    file: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    folder: Entity<SelectState<Vec<FolderChoice>>>,
    color: Entity<SelectState<Vec<ColorChoice>>>,
    password_mode: PasswordMode,
    ssl_mode: Entity<SelectState<Vec<SslChoice>>>,
    /// The CA file, for the verifying SSL modes.
    ca_cert: Entity<InputState>,
    client_cert: Entity<InputState>,
    client_key: Entity<InputState>,
    ssh_enabled: bool,
    /// The `~/.ssh/config` alias, typed or picked from the list under it.
    ssh_host: Entity<InputState>,
    ssh_aliases: Entity<ListState<AliasList>>,
    read_only: bool,
    errors: FieldErrors,
    /// The tab shown; servers only, as SQLite has no SSL.
    section: Section,
    test: TestStatus,
    saving: bool,
    save_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

fn color_label(color: ConnectionColor) -> SharedString {
    match color {
        ConnectionColor::None => t!("connection_dialog.color.none"),
        ConnectionColor::Red => t!("connection_dialog.color.red"),
        ConnectionColor::Yellow => t!("connection_dialog.color.yellow"),
        ConnectionColor::Green => t!("connection_dialog.color.green"),
        ConnectionColor::Cyan => t!("connection_dialog.color.cyan"),
        ConnectionColor::Blue => t!("connection_dialog.color.blue"),
        ConnectionColor::Magenta => t!("connection_dialog.color.magenta"),
    }
    .into()
}

/// A label colour in the picker: its swatch next to its name, both in the
/// list and in the closed field.
#[derive(Clone)]
struct ColorChoice {
    color: ConnectionColor,
    /// `None` for "no colour", drawn as an empty ring.
    fill: Option<Hsla>,
    ring: Hsla,
}

impl ColorChoice {
    fn new(color: ConnectionColor, cx: &App) -> Self {
        Self {
            color,
            fill: color_of(color, cx),
            ring: cx.theme().muted_foreground,
        }
    }

    fn row(&self) -> AnyElement {
        let swatch = div().size_3().flex_none().rounded_full();
        let swatch = match self.fill {
            Some(fill) => swatch.bg(fill),
            None => swatch.border_1().border_color(self.ring),
        };
        h_flex()
            .gap_2()
            .items_center()
            .child(swatch)
            .child(color_label(self.color))
            .into_any_element()
    }
}

impl SelectItem for ColorChoice {
    type Value = ConnectionColor;

    fn title(&self) -> SharedString {
        color_label(self.color)
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(self.row())
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.row()
    }

    fn value(&self) -> &ConnectionColor {
        &self.color
    }
}

/// A navigator folder to put the connection in, or none.
#[derive(Clone)]
struct FolderChoice {
    id: Option<FolderId>,
    name: SharedString,
}

impl SelectItem for FolderChoice {
    type Value = Option<FolderId>;

    fn title(&self) -> SharedString {
        self.name.clone()
    }

    fn value(&self) -> &Option<FolderId> {
        &self.id
    }
}

pub(crate) fn ssl_label(mode: SslMode) -> SharedString {
    match mode {
        SslMode::Disable => t!("connection_dialog.ssl.disable"),
        SslMode::Prefer => t!("connection_dialog.ssl.prefer"),
        SslMode::Require => t!("connection_dialog.ssl.require"),
        SslMode::VerifyCa => t!("connection_dialog.ssl.verify_ca"),
        SslMode::VerifyFull => t!("connection_dialog.ssl.verify_full"),
    }
    .into()
}

fn ssl_description(mode: SslMode) -> SharedString {
    match mode {
        SslMode::Disable => t!("connection_dialog.ssl.disable_description"),
        SslMode::Prefer => t!("connection_dialog.ssl.prefer_description"),
        SslMode::Require => t!("connection_dialog.ssl.require_description"),
        SslMode::VerifyCa => t!("connection_dialog.ssl.verify_ca_description"),
        SslMode::VerifyFull => t!("connection_dialog.ssl.verify_full_description"),
    }
    .into()
}

#[derive(Clone)]
struct SslChoice(SslMode);

impl SelectItem for SslChoice {
    type Value = SslMode;

    fn title(&self) -> SharedString {
        ssl_label(self.0)
    }

    fn value(&self) -> &SslMode {
        &self.0
    }
}

/// The SSL modes `kind` offers; a server's when it has none, so the
/// picker keeps its items while the form shows a SQLite file.
fn ssl_choices(kind: DbKind) -> Vec<SslChoice> {
    let kind = if kind.is_file() {
        DbKind::Postgres
    } else {
        kind
    };
    kind.ssl_modes().iter().copied().map(SslChoice).collect()
}

/// The `~/.ssh/config` aliases under the SSH host field, narrowed to what
/// is typed: those starting with it first, then those containing it, case
/// ignored. Picking one writes it into the field.
pub(crate) struct AliasList {
    input: Entity<InputState>,
    all: Vec<SharedString>,
    matches: Vec<SharedString>,
    selected: Option<usize>,
    /// Whether the list is up under the field, as far as it can tell: from a
    /// search with rows until a row is picked or Escape closes it.
    open: bool,
    /// Set when a click opens the list on an alias already in the field:
    /// the next search lists every alias, to pick another.
    browse: bool,
}

impl AliasList {
    fn new(input: &Entity<InputState>) -> Self {
        Self {
            input: input.clone(),
            all: Vec::new(),
            matches: Vec::new(),
            selected: None,
            open: false,
            browse: false,
        }
    }
}

/// `aliases` that contain `query`, case ignored, those starting with it first.
fn matching_aliases(aliases: &[SharedString], query: &str) -> Vec<SharedString> {
    let query = query.trim().to_lowercase();
    let (mut starts, mut contains) = (Vec::new(), Vec::new());
    for alias in aliases {
        let lower = alias.to_lowercase();
        if lower.starts_with(&query) {
            starts.push(alias.clone());
        } else if lower.contains(&query) {
            contains.push(alias.clone());
        }
    }
    starts.extend(contains);
    starts
}

impl ListDelegate for AliasList {
    type Item = ListItem;

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        let complete = self.all.iter().any(|alias| alias.as_ref() == query.trim());
        self.matches = if std::mem::take(&mut self.browse) && complete {
            self.all.clone()
        } else {
            // An alias typed out in full needs no list.
            matching_aliases(&self.all, query)
                .into_iter()
                .filter(|alias| alias.as_ref() != query.trim())
                .collect()
        };
        self.selected = None;
        self.open = !self.matches.is_empty();
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.matches.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let alias = self.matches.get(ix.row)?;
        Some(
            ListItem::new(SharedString::from(format!("ssh-alias-{alias}")))
                .selected(self.selected == Some(ix.row))
                .child(alias.clone()),
        )
    }

    fn item_accessibility_label(&self, ix: IndexPath, _: &App) -> Option<SharedString> {
        self.matches.get(ix.row).cloned()
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| ix.row);
        cx.notify();
    }

    fn cancel(&mut self, _: &mut Window, _: &mut Context<ListState<Self>>) {
        self.open = false;
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(alias) = self.selected.and_then(|row| self.matches.get(row)).cloned() else {
            return;
        };
        self.open = false;
        self.input
            .update(cx, |input, cx| input.set_value(alias, window, cx));
    }
}

/// Where the save dialog for a new database opens when the form has no file.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// A path typed or picked, or `None` when the field is empty.
fn non_empty_path(value: SharedString) -> Option<PathBuf> {
    non_empty(value).map(PathBuf::from)
}

/// Ask the system's file dialog for one file.
fn pick_file(window: &mut Window, cx: &mut App) -> Task<Option<PathBuf>> {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(t!("connection_dialog.choose").into()),
    });
    window.spawn(cx, async move |_| match picked.await {
        Ok(Ok(Some(paths))) => paths.into_iter().next(),
        Ok(Ok(None)) | Err(_) => None,
        Ok(Err(err)) => {
            tracing::warn!("opening the file dialog: {err}");
            None
        }
    })
}

fn non_empty(value: SharedString) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

impl ConnectionForm {
    fn new(
        connections: Entity<Connections>,
        mode: FormMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let layout = connections.read(cx).layout();
        let (base, is_new, password_source, folder) = match mode {
            FormMode::New(folder) => (ConnectionConfig::new(DbKind::MySql), true, None, folder),
            FormMode::Edit(config) => {
                let id = config.id;
                (config, false, Some(id), layout.folder_of(id))
            }
            FormMode::Copy { config, original } => {
                (config, true, Some(original), layout.folder_of(original))
            }
        };
        let folders: Vec<FolderChoice> = std::iter::once(FolderChoice {
            id: None,
            name: t!("connection_dialog.no_folder").into(),
        })
        .chain(layout.folders().map(|folder| FolderChoice {
            id: Some(folder.id),
            name: folder.name.clone().into(),
        }))
        .collect();
        let folder_index = folders
            .iter()
            .position(|choice| choice.id == folder)
            .unwrap_or(0);
        let input =
            |value: &str, placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
                let value = value.to_owned();
                let placeholder = placeholder.to_owned();
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(placeholder)
                        .default_value(value)
                })
            };
        let password_placeholder = match (is_new, password_source) {
            (_, None) => SharedString::default(),
            (false, Some(_)) => t!("connection_dialog.placeholder.password_unchanged").into(),
            (true, Some(_)) => t!("connection_dialog.placeholder.password_from_original").into(),
        };
        let color_index = ConnectionColor::ALL.iter().position(|c| *c == base.color);
        let colors = ConnectionColor::ALL
            .iter()
            .map(|c| ColorChoice::new(*c, cx))
            .collect();

        let ssl_modes = ssl_choices(base.kind);
        let ssl_index = ssl_modes.iter().position(|m| m.0 == base.ssl_mode);
        let ssl_mode =
            cx.new(|cx| SelectState::new(ssl_modes, ssl_index.map(IndexPath::new), window, cx));
        let ssl_changed = cx.subscribe(&ssl_mode, |this, _, _: &SelectEvent<_>, cx| {
            this.errors.client_cert = None;
            this.errors.client_key = None;
            this.test = TestStatus::Idle;
            cx.notify();
        });
        let path = |path: &Option<PathBuf>| {
            path.as_deref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let files = &base.ssl_files;
        let ca_cert = input(
            &path(&files.ca_cert),
            &t!("connection_dialog.placeholder.ca_cert"),
            window,
            cx,
        );
        let client_cert = input(
            &path(&files.client_cert),
            &t!("connection_dialog.placeholder.optional"),
            window,
            cx,
        );
        let client_key = input(
            &path(&files.client_key),
            &t!("connection_dialog.placeholder.optional"),
            window,
            cx,
        );
        let ssh_host = input(
            base.ssh_host.as_deref().unwrap_or(""),
            &t!("connection_dialog.placeholder.ssh_host"),
            window,
            cx,
        );
        let ssh_aliases = cx.new(|cx| ListState::new(AliasList::new(&ssh_host), window, cx));
        // Tabbing into the field shows the aliases as a click does; leaving
        // it closes the list without telling the list.
        let alias_focus =
            cx.subscribe_in(
                &ssh_host,
                window,
                |this, _, event, window, cx| match event {
                    InputEvent::Focus => this.show_aliases(window, cx),
                    InputEvent::Blur => this
                        .ssh_aliases
                        .update(cx, |list, _| list.delegate_mut().open = false),
                    // Typing filters again, even if a click asked for every alias.
                    InputEvent::Change => this
                        .ssh_aliases
                        .update(cx, |list, _| list.delegate_mut().browse = false),
                    _ => {}
                },
            );
        // Off the UI thread: the config may include other files.
        let read = cx.background_spawn(async { dataforge_driver::host_aliases() });
        let list = ssh_aliases.clone();
        cx.spawn(async move |_, cx| {
            let aliases = read.await;
            list.update(cx, |list, cx| {
                list.delegate_mut().all = aliases.into_iter().map(SharedString::from).collect();
                cx.notify();
            });
        })
        .detach();

        let (host, port, file) = if base.kind.is_file() {
            let server = ConnectionConfig::new(DbKind::MySql);
            (server.host, server.port, base.host.clone())
        } else {
            (base.host.clone(), base.port, String::new())
        };

        Self {
            name: input(
                &base.name,
                &t!("connection_dialog.placeholder.name"),
                window,
                cx,
            ),
            host: input(&host, &t!("connection_dialog.placeholder.host"), window, cx),
            port: input(&port.to_string(), "", window, cx),
            file: input(&file, &t!("connection_dialog.placeholder.file"), window, cx),
            username: input(&base.username, "", window, cx),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(password_placeholder)
            }),
            database: input(
                base.database.as_deref().unwrap_or(""),
                &t!("connection_dialog.placeholder.optional"),
                window,
                cx,
            ),
            folder: cx.new(|cx| {
                SelectState::new(folders, Some(IndexPath::new(folder_index)), window, cx)
            }),
            color: cx
                .new(|cx| SelectState::new(colors, color_index.map(IndexPath::new), window, cx)),
            kind: base.kind,
            password_mode: base.password_mode,
            ssl_mode,
            ca_cert,
            client_cert,
            client_key,
            ssh_enabled: base.ssh_host.is_some(),
            ssh_host,
            ssh_aliases,
            read_only: base.read_only,
            connections,
            base,
            is_new,
            password_source,
            errors: FieldErrors::default(),
            section: Section::General,
            test: TestStatus::Idle,
            saving: false,
            save_error: None,
            _subscriptions: vec![ssl_changed, alias_focus],
        }
    }

    fn ssl_mode(&self, cx: &App) -> SslMode {
        self.ssl_mode
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default()
    }

    fn set_kind(&mut self, kind: DbKind, window: &mut Window, cx: &mut Context<Self>) {
        if kind == self.kind {
            return;
        }
        // Follow the engine's default port unless the user typed their own.
        // SQLite has none, so the port field keeps the last server's.
        let port = self.port.read(cx).value();
        let server = |kind: DbKind| (!kind.is_file()).then(|| kind.default_port().to_string());
        if !kind.is_file()
            && (server(self.kind).as_deref() == Some(port.trim()) || port.trim().is_empty())
        {
            let default = kind.default_port().to_string();
            self.port
                .update(cx, |port, cx| port.set_value(default, window, cx));
        }
        if !kind.is_file() {
            // Keep the mode when the new kind offers it, else the strictest:
            // a connection that verified does not quietly stop verifying.
            let mode = self.ssl_mode(cx);
            let mode = if kind.ssl_modes().contains(&mode) {
                mode
            } else {
                SslMode::VerifyFull
            };
            self.ssl_mode.update(cx, |select, cx| {
                select.set_items(ssl_choices(kind), window, cx);
                select.set_selected_value(&mode, window, cx);
            });
        }
        if kind.is_file() {
            self.section = Section::General;
        }
        self.kind = kind;
        self.errors = FieldErrors::default();
        self.test = TestStatus::Idle;
        cx.notify();
    }

    /// Pick the database file with the system's file dialog.
    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = pick_file(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = picked.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.use_file(&path, window, cx))
                .ok();
        })
        .detach();
    }

    /// Name a new database file with the system's save dialog and create it
    /// there, empty.
    fn create_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = non_empty_path(self.file.read(cx).value());
        let directory = current
            .as_deref()
            .and_then(Path::parent)
            .filter(|dir| dir.is_dir())
            .map(Path::to_path_buf)
            .or_else(home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let name = non_empty(self.name.read(cx).value()).unwrap_or_else(|| "database".to_owned());
        // A name can hold characters no file name may.
        let name: String = name
            .chars()
            .map(|c| {
                if matches!(c, '/' | '\\' | ':') {
                    '-'
                } else {
                    c
                }
            })
            .collect();
        let picked = cx.prompt_for_new_path(&directory, Some(&format!("{name}.db")));
        cx.spawn_in(window, async move |this, cx| {
            let path = match picked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(err)) => {
                    tracing::warn!("opening the save dialog: {err}");
                    return;
                }
            };
            let created = {
                let path = path.clone();
                cx.background_spawn(async move { dataforge_driver::create_sqlite_database(&path) })
                    .await
            };
            this.update_in(cx, |this, window, cx| match created {
                Ok(()) => this.use_file(&path, window, cx),
                Err(err) => {
                    this.test = TestStatus::Failed(err.to_string().into());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Put a picked or created database file in the form.
    fn use_file(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        // An unnamed connection takes the file's name, e.g. `app` for
        // `app.db`.
        if self.name.read(cx).value().trim().is_empty()
            && let Some(stem) = path.file_stem()
        {
            let stem = stem.to_string_lossy().into_owned();
            self.name
                .update(cx, |name, cx| name.set_value(stem, window, cx));
        }
        let path = path.to_string_lossy().into_owned();
        self.file
            .update(cx, |file, cx| file.set_value(path, window, cx));
        self.errors.file = None;
        self.test = TestStatus::Idle;
        cx.notify();
    }

    /// Pick a certificate or key file into `field`.
    fn browse_into(
        &mut self,
        field: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = pick_file(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = picked.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                let path = path.to_string_lossy().into_owned();
                field.update(cx, |field, cx| field.set_value(path, window, cx));
                this.errors.client_cert = None;
                this.errors.client_key = None;
                this.test = TestStatus::Idle;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The SSL files typed; a client certificate needs its key and the
    /// other way round, unless SSL is off and they go unused.
    fn ssl_files(&self, errors: &mut FieldErrors, cx: &App) -> SslFiles {
        let files = SslFiles {
            ca_cert: non_empty_path(self.ca_cert.read(cx).value()),
            client_cert: non_empty_path(self.client_cert.read(cx).value()),
            client_key: non_empty_path(self.client_key.read(cx).value()),
        };
        if self.ssl_mode(cx) != SslMode::Disable {
            match (&files.client_cert, &files.client_key) {
                (Some(_), None) => {
                    errors.client_key =
                        Some(t!("connection_dialog.error.client_key_missing").into())
                }
                (None, Some(_)) => {
                    errors.client_cert =
                        Some(t!("connection_dialog.error.client_cert_missing").into())
                }
                _ => {}
            }
        }
        files
    }

    /// The connection described by the form, or the reasons it is not valid.
    fn config(&self, cx: &App) -> Result<ConnectionConfig, Box<FieldErrors>> {
        if self.kind.is_file() {
            return self.file_config(cx);
        }
        let mut errors = FieldErrors::default();
        let name = non_empty(self.name.read(cx).value());
        let host = non_empty(self.host.read(cx).value());
        let port = self
            .port
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0);
        if name.is_none() {
            errors.name = Some(t!("connection_dialog.error.name_missing").into());
        }
        if host.is_none() {
            errors.host = Some(t!("connection_dialog.error.host_missing").into());
        }
        if port.is_none() {
            errors.port = Some(t!("connection_dialog.error.port_invalid").into());
        }
        let ssl_files = self.ssl_files(&mut errors, cx);
        let ssh_host = if self.ssh_enabled {
            let alias = non_empty(self.ssh_host.read(cx).value());
            if alias.is_none() {
                errors.ssh_host = Some(t!("connection_dialog.error.ssh_host_missing").into());
            }
            alias
        } else {
            None
        };
        if !errors.is_empty() {
            return Err(Box::new(errors));
        }
        let color = self
            .color
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        Ok(ConnectionConfig {
            name: name.unwrap_or_default(),
            kind: self.kind,
            host: host.unwrap_or_default(),
            port: port.unwrap_or_default(),
            username: self.username.read(cx).value().trim().to_owned(),
            password_mode: self.password_mode,
            database: non_empty(self.database.read(cx).value()),
            ssl_mode: self.ssl_mode(cx),
            ssl_files,
            ssh_host,
            color,
            read_only: self.read_only,
            ..self.base.clone()
        })
    }

    /// A SQLite connection: a file, and none of a server's settings.
    fn file_config(&self, cx: &App) -> Result<ConnectionConfig, Box<FieldErrors>> {
        let mut errors = FieldErrors::default();
        let name = non_empty(self.name.read(cx).value());
        let file = non_empty(self.file.read(cx).value());
        if name.is_none() {
            errors.name = Some(t!("connection_dialog.error.name_missing").into());
        }
        if file.is_none() {
            errors.file = Some(t!("connection_dialog.error.file_missing").into());
        }
        let (Some(name), Some(file)) = (name, file) else {
            return Err(Box::new(errors));
        };
        let color = self
            .color
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        Ok(ConnectionConfig {
            name,
            kind: self.kind,
            host: file,
            port: 0,
            username: String::new(),
            // Saving with this mode also removes a password left in the
            // keyring from when the connection was a server.
            password_mode: PasswordMode::AskEveryTime,
            database: None,
            ssl_mode: SslMode::default(),
            ssl_files: SslFiles::default(),
            ssh_host: None,
            color,
            read_only: self.read_only,
            ..self.base.clone()
        })
    }

    fn typed_password(&self, cx: &App) -> Option<String> {
        if self.kind.is_file() {
            return None;
        }
        let value = self.password.read(cx).value();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// The password to use: what was typed, else the stored one of
    /// [`Self::password_source`] when the connection keeps it in the keyring.
    fn resolve_password(
        &self,
        config: &ConnectionConfig,
        cx: &App,
    ) -> Task<Result<Option<String>, String>> {
        if let Some(typed) = self.typed_password(cx) {
            return Task::ready(Ok(Some(typed)));
        }
        if config.kind.is_file() {
            return Task::ready(Ok(None));
        }
        match self.password_source {
            Some(source) if config.password_mode == PasswordMode::Keyring => {
                self.connections.read(cx).password(source, cx)
            }
            _ => Task::ready(Ok(None)),
        }
    }

    /// Validate, then show the errors (if any) next to their fields.
    fn checked_config(&mut self, cx: &mut Context<Self>) -> Option<ConnectionConfig> {
        match self.config(cx) {
            Ok(config) => {
                self.errors = FieldErrors::default();
                Some(config)
            }
            Err(errors) => {
                // Show the tab with the first error.
                self.section = errors.section().unwrap_or(self.section);
                self.errors = *errors;
                cx.notify();
                None
            }
        }
    }

    pub fn test_connection(&mut self, cx: &mut Context<Self>) {
        if matches!(self.test, TestStatus::Testing) {
            return;
        }
        let Some(config) = self.checked_config(cx) else {
            return;
        };
        let password = self.resolve_password(&config, cx);
        let file = config.kind.is_file();
        // Nothing typed, and the keyring was expected to supply it.
        let expects_stored = self.typed_password(cx).is_none()
            && !config.kind.is_file()
            && self.password_source.is_some()
            && config.password_mode == PasswordMode::Keyring;
        self.test = TestStatus::Testing;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let password = match password.await {
                Ok(None) if expects_stored => {
                    this.update(cx, |this, cx| {
                        this.test = TestStatus::Failed(
                            t!("connection_dialog.test.no_stored_password").into(),
                        );
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                Ok(password) => password,
                Err(err) => {
                    this.update(cx, |this, cx| {
                        this.test = TestStatus::Failed(err.into());
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let attempt = runtime::spawn(async move {
                dataforge_driver::test_connection(&config, password.as_deref()).await
            });
            let status = match attempt.await {
                Ok(Ok(info)) if file => TestStatus::Succeeded(
                    t!("connection_dialog.test.opened", version = info.version).into(),
                ),
                Ok(Ok(info)) => TestStatus::Succeeded(
                    t!("connection_dialog.test.connected", version = info.version).into(),
                ),
                Ok(Err(err)) => TestStatus::Failed(err.to_string().into()),
                Err(err) => {
                    TestStatus::Failed(t!("connection_dialog.test.interrupted", error = err).into())
                }
            };
            this.update(cx, |this, cx| {
                this.test = status;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(config) = self.checked_config(cx) else {
            return;
        };
        // An empty field means "unchanged" when editing. A copy has no stored
        // password of its own yet, so it takes the original's.
        let password = if self.is_new {
            self.resolve_password(&config, cx)
        } else {
            Task::ready(Ok(self.typed_password(cx)))
        };
        let connections = self.connections.clone();
        let folder = self.folder.read(cx).selected_value().copied().flatten();
        self.saving = true;
        self.save_error = None;
        cx.notify();
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = async {
                let change = match password.await? {
                    Some(password) => PasswordChange::Set(password),
                    None => PasswordChange::Keep,
                };
                connections
                    .update(cx, |connections, cx| {
                        connections.save(config, change, folder, cx)
                    })
                    .await
            }
            .await;
            this.update(cx, |this, cx| {
                this.saving = false;
                match result {
                    Ok(()) => {
                        window_handle
                            .update(cx, |_, window, cx| window.close_dialog(cx))
                            .ok();
                    }
                    Err(err) => this.save_error = Some(err.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A path field with a button that picks the file.
    fn file_input(
        &self,
        id: &'static str,
        field: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let target = field.clone();
        Input::new(field).id(id).cleanable(true).suffix(
            Button::new(SharedString::from(format!("{id}-browse")))
                .ghost()
                .xsmall()
                .icon(IconName::FolderOpen)
                .tooltip(SharedString::from(t!("connection_dialog.browse")))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.browse_into(target.clone(), window, cx)
                })),
        )
    }

    fn render_test_status(&self, cx: &App) -> Option<AnyElement> {
        let (text, color): (SharedString, Hsla) = match &self.test {
            TestStatus::Idle => return None,
            TestStatus::Testing => (
                t!("connection_dialog.test.testing").into(),
                cx.theme().muted_foreground,
            ),
            TestStatus::Succeeded(message) => (message.clone(), cx.theme().success),
            TestStatus::Failed(message) => (message.clone(), cx.theme().danger),
        };
        Some(
            div()
                .id("connection-test-status")
                .text_sm()
                .text_color(color)
                .child(text)
                .into_any_element(),
        )
    }
}

impl ConnectionForm {
    fn render_general(&self, cx: &mut Context<Self>) -> Form {
        let kind_index = DbKind::ALL.iter().position(|k| *k == self.kind);
        let password_index = Some(match self.password_mode {
            PasswordMode::Keyring => 0,
            PasswordMode::AskEveryTime => 1,
        });
        let file = self.kind.is_file();
        Form::new()
            .columns(2)
            .child(
                Field::new()
                    .label(SharedString::from(t!("connection_dialog.field.kind")))
                    .col_span(2)
                    .child(
                        RadioGroup::horizontal("connection-kind")
                            .children(DbKind::ALL.map(DbKind::display_name))
                            .selected_index(kind_index)
                            .on_change(cx.listener(|this, ix: &usize, window, cx| {
                                this.set_kind(DbKind::ALL[*ix], window, cx)
                            })),
                    ),
            )
            .child(
                Field::new()
                    .label(SharedString::from(t!("connection_dialog.field.name")))
                    .required(true)
                    .col_span(2)
                    .when_some(self.errors.name.clone(), |field, err| field.error(err))
                    .child(Input::new(&self.name).id("connection-name")),
            )
            .when(file, |form| {
                form.child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.file")))
                        .required(true)
                        .col_span(2)
                        .when_some(self.errors.file.clone(), |field, err| field.error(err))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Input::new(&self.file).id("connection-file").flex_1())
                                .child(
                                    Button::new("browse-file")
                                        .outline()
                                        .label(SharedString::from(t!("connection_dialog.browse")))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.browse(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("create-file")
                                        .outline()
                                        .label(SharedString::from(t!("connection_dialog.create")))
                                        .tooltip(SharedString::from(t!(
                                            "connection_dialog.create_tooltip"
                                        )))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.create_file(window, cx)
                                        })),
                                ),
                        ),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.folder")))
                        .col_span(2)
                        .child(Select::new(&self.folder).id("connection-folder")),
                )
            })
            .when(!file, |form| {
                form.child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.host")))
                        .required(true)
                        .when_some(self.errors.host.clone(), |field, err| field.error(err))
                        .child(Input::new(&self.host).id("connection-host")),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.port")))
                        .required(true)
                        .when_some(self.errors.port.clone(), |field, err| field.error(err))
                        .child(Input::new(&self.port).id("connection-port")),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.user")))
                        .child(Input::new(&self.username).id("connection-username")),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.password")))
                        .child(
                            Input::new(&self.password)
                                .id("connection-password")
                                .mask_toggle(),
                        ),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!(
                            "connection_dialog.field.password_storage"
                        )))
                        .col_span(2)
                        .child(
                            RadioGroup::horizontal("password-mode")
                                .children([
                                    SharedString::from(t!(
                                        "connection_dialog.password_mode.keyring"
                                    )),
                                    SharedString::from(t!("connection_dialog.password_mode.ask")),
                                ])
                                .selected_index(password_index)
                                .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                    this.password_mode = if *ix == 0 {
                                        PasswordMode::Keyring
                                    } else {
                                        PasswordMode::AskEveryTime
                                    };
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.database")))
                        .child(Input::new(&self.database).id("connection-database")),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.folder")))
                        .child(Select::new(&self.folder).id("connection-folder")),
                )
            })
            .child(
                Field::new()
                    .label(SharedString::from(t!("connection_dialog.field.color")))
                    .child(Select::new(&self.color)),
            )
            .child(
                Field::new().label_indent(false).items_end().child(
                    Switch::new("read-only")
                        .label(SharedString::from(t!("connection_dialog.field.read_only")))
                        .checked(self.read_only)
                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                            this.read_only = *checked;
                            cx.notify();
                        })),
                ),
            )
    }

    fn render_ssh(&self, cx: &mut Context<Self>) -> Form {
        let enabled = self.ssh_enabled;
        Form::new()
            .child(
                Field::new()
                    .label_indent(false)
                    .description(SharedString::from(t!("connection_dialog.ssh.description")))
                    .child(
                        Switch::new("ssh-enabled")
                            .label(SharedString::from(t!("connection_dialog.ssh.enabled")))
                            .checked(enabled)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.ssh_enabled = *checked;
                                this.errors.ssh_host = None;
                                this.test = TestStatus::Idle;
                                cx.notify();
                            })),
                    ),
            )
            .when(enabled, |form| {
                form.child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.ssh_host")))
                        .description(SharedString::from(t!(
                            "connection_dialog.ssh.host_description"
                        )))
                        .when_some(self.errors.ssh_host.clone(), |field, err| field.error(err))
                        .child(self.alias_input(cx)),
                )
            })
    }

    /// The alias field; clicking it lists the `~/.ssh/config` aliases, and
    /// typing narrows them.
    fn alias_input(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.show_aliases(window, cx)),
            )
            .child(
                Input::new(&self.ssh_host)
                    .id("connection-ssh-host")
                    .list(&self.ssh_aliases),
            )
    }

    /// Open the alias list for what the field holds, as Down does.
    fn show_aliases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.ssh_host.focus_handle(cx).is_focused(window);
        if focused && !self.ssh_aliases.read(cx).delegate().open {
            self.ssh_aliases
                .update(cx, |list, _| list.delegate_mut().browse = true);
            window.dispatch_action(Box::new(MoveDown), cx);
        }
    }

    fn render_ssl(&self, cx: &mut Context<Self>) -> Form {
        let mode = self.ssl_mode(cx);
        Form::new()
            .columns(2)
            .child(
                Field::new()
                    .label(SharedString::from(t!("connection_dialog.field.ssl_mode")))
                    .description(ssl_description(mode))
                    .child(Select::new(&self.ssl_mode).id("connection-ssl-mode")),
            )
            .when(mode.verifies(), |form| {
                form.child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.ca_cert")))
                        .col_span(2)
                        .child(self.file_input("connection-ca-cert", &self.ca_cert, cx)),
                )
            })
            .when(mode != SslMode::Disable, |form| {
                form.child(
                    Field::new()
                        .label(SharedString::from(t!(
                            "connection_dialog.field.client_cert"
                        )))
                        .col_span(2)
                        .description(SharedString::from(t!(
                            "connection_dialog.client_cert_description"
                        )))
                        .when_some(self.errors.client_cert.clone(), |field, err| {
                            field.error(err)
                        })
                        .child(self.file_input("connection-client-cert", &self.client_cert, cx)),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("connection_dialog.field.client_key")))
                        .col_span(2)
                        .description(SharedString::from(t!(
                            "connection_dialog.client_key_description"
                        )))
                        .when_some(self.errors.client_key.clone(), |field, err| {
                            field.error(err)
                        })
                        .child(self.file_input("connection-client-key", &self.client_key, cx)),
                )
            })
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let server = !self.kind.is_file();
        let section = if server {
            self.section
        } else {
            Section::General
        };
        let general = self.render_general(cx);

        v_flex()
            .gap_3()
            .when(server, |this| {
                this.child(
                    TabBar::new("connection-sections")
                        .selected_index(section as usize)
                        .children(Section::ALL.map(|section| Tab::new().label(section.label())))
                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                            this.section = Section::ALL[*ix];
                            cx.notify();
                        })),
                )
            })
            .child(match section {
                Section::General => div().child(general),
                // The general tab stays in the layout, unseen, so the dialog
                // keeps its size from tab to tab.
                other => div()
                    .relative()
                    .child(div().invisible().child(general))
                    .child(div().absolute().inset_0().child(match other {
                        Section::Ssl => self.render_ssl(cx),
                        _ => self.render_ssh(cx),
                    })),
            })
            .children(self.render_test_status(cx))
            .when_some(self.save_error.clone(), |this, err| {
                this.child(
                    div()
                        .id("connection-save-error")
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(err),
                )
            })
    }
}

enum FormMode {
    /// A new connection, put in the folder given.
    New(Option<FolderId>),
    Edit(ConnectionConfig),
    Copy {
        config: ConnectionConfig,
        original: ConnectionId,
    },
}

/// Open the dialog to edit `existing`, or to create a connection in
/// `folder` when there is none.
pub fn open(
    connections: Entity<Connections>,
    existing: Option<ConnectionConfig>,
    folder: Option<FolderId>,
    window: &mut Window,
    cx: &mut App,
) {
    let (title, mode) = match existing {
        Some(config) => (t!("connection_dialog.title.edit"), FormMode::Edit(config)),
        None => (t!("connection_dialog.title.new"), FormMode::New(folder)),
    };
    open_form(connections, title, mode, window, cx);
}

/// Open the dialog prefilled with `copy`, a duplicate of `original`, saved as
/// a new connection.
pub fn open_copy(
    connections: Entity<Connections>,
    copy: ConnectionConfig,
    original: ConnectionId,
    window: &mut Window,
    cx: &mut App,
) {
    let mode = FormMode::Copy {
        config: copy,
        original,
    };
    open_form(
        connections,
        t!("connection_dialog.title.copy"),
        mode,
        window,
        cx,
    );
}

fn open_form(
    connections: Entity<Connections>,
    title: impl Into<SharedString>,
    mode: FormMode,
    window: &mut Window,
    cx: &mut App,
) {
    let title = title.into();
    let form = cx.new(|cx| ConnectionForm::new(connections, mode, window, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let state = form.read(cx);
        let testing = matches!(state.test, TestStatus::Testing);
        let saving = state.saving;
        dialog
            .title(title.clone())
            .w(px(DIALOG_WIDTH))
            .child(form.clone())
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("test-connection")
                            .outline()
                            .label(SharedString::from(t!("connection_dialog.test_connection")))
                            .loading(testing)
                            .on_click({
                                let form = form.clone();
                                move |_, _, cx| form.update(cx, |form, cx| form.test_connection(cx))
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel")
                            .outline()
                            .label(SharedString::from(t!("connection_dialog.cancel")))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-connection")
                            .primary()
                            .label(SharedString::from(t!("connection_dialog.save")))
                            .loading(saving)
                            .disabled(saving)
                            .on_click({
                                let form = form.clone();
                                move |_, window, cx| {
                                    form.update(cx, |form, cx| form.save(window, cx))
                                }
                            }),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use gpui_kit::SharedString;

    use super::matching_aliases;

    #[test]
    fn aliases_starting_with_the_text_come_first_case_ignored() {
        let aliases: Vec<SharedString> = ["prod-db", "staging-db", "bastion", "DB-backup"]
            .map(SharedString::from)
            .to_vec();
        assert_eq!(
            matching_aliases(&aliases, " db"),
            ["DB-backup", "prod-db", "staging-db"]
        );
        assert_eq!(matching_aliases(&aliases, "").len(), 4);
        assert!(matching_aliases(&aliases, "nope").is_empty());
    }
}
