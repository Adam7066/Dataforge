//! The "new / edit connection" dialog.
//!
//! [`ConnectionForm`] owns the field state, validation, the connection test,
//! and saving. [`open`] puts it in a dialog whose footer calls those methods,
//! so a failed save keeps the dialog open with the user's input intact.

use dataforge_core::{
    ConnectionColor, ConnectionConfig, ConnectionId, DbKind, FolderId, PasswordMode, SslMode,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    form::{Field, Form},
    h_flex,
    input::{Input, InputState},
    radio::RadioGroup,
    select::{Select, SelectItem, SelectState},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::connections::{Connections, PasswordChange};
use crate::navigator::color_of;
use crate::runtime;

const DIALOG_WIDTH: f32 = 560.;

enum TestStatus {
    Idle,
    Testing,
    Succeeded(SharedString),
    Failed(SharedString),
}

#[derive(Default)]
struct FieldErrors {
    name: Option<&'static str>,
    host: Option<&'static str>,
    port: Option<&'static str>,
    file: Option<&'static str>,
}

impl FieldErrors {
    fn is_empty(&self) -> bool {
        self.name.is_none() && self.host.is_none() && self.port.is_none() && self.file.is_none()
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
    ssl_mode: SslMode,
    read_only: bool,
    errors: FieldErrors,
    test: TestStatus,
    saving: bool,
    save_error: Option<SharedString>,
}

fn color_label(color: ConnectionColor) -> &'static str {
    match color {
        ConnectionColor::None => "無",
        ConnectionColor::Red => "紅",
        ConnectionColor::Yellow => "黃",
        ConnectionColor::Green => "綠",
        ConnectionColor::Cyan => "青",
        ConnectionColor::Blue => "藍",
        ConnectionColor::Magenta => "紫",
    }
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
        color_label(self.color).into()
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

fn ssl_label(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "停用",
        SslMode::Prefer => "可用時加密",
        SslMode::Require => "必須加密",
    }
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
            name: "不放資料夾".into(),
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
            (_, None) => "",
            (false, Some(_)) => "留空表示不變更",
            (true, Some(_)) => "留空表示沿用原連線的密碼",
        };
        let color_index = ConnectionColor::ALL.iter().position(|c| *c == base.color);
        let colors = ConnectionColor::ALL
            .iter()
            .map(|c| ColorChoice::new(*c, cx))
            .collect();

        let (host, port, file) = if base.kind.is_file() {
            let server = ConnectionConfig::new(DbKind::MySql);
            (server.host, server.port, base.host.clone())
        } else {
            (base.host.clone(), base.port, String::new())
        };

        Self {
            name: input(&base.name, "例如 prod-mysql", window, cx),
            host: input(&host, "主機名稱或 IP", window, cx),
            port: input(&port.to_string(), "", window, cx),
            file: input(&file, "例如 /home/me/app.db", window, cx),
            username: input(&base.username, "", window, cx),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(password_placeholder)
            }),
            database: input(base.database.as_deref().unwrap_or(""), "選填", window, cx),
            folder: cx.new(|cx| {
                SelectState::new(folders, Some(IndexPath::new(folder_index)), window, cx)
            }),
            color: cx
                .new(|cx| SelectState::new(colors, color_index.map(IndexPath::new), window, cx)),
            kind: base.kind,
            password_mode: base.password_mode,
            ssl_mode: base.ssl_mode,
            read_only: base.read_only,
            connections,
            base,
            is_new,
            password_source,
            errors: FieldErrors::default(),
            test: TestStatus::Idle,
            saving: false,
            save_error: None,
        }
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
        self.kind = kind;
        self.errors = FieldErrors::default();
        self.test = TestStatus::Idle;
        cx.notify();
    }

    /// Pick the database file with the system's file dialog.
    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("選擇".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let path = match picked.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(err)) => {
                    tracing::warn!("opening the file dialog: {err}");
                    None
                }
            };
            let Some(path) = path else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                // An unnamed connection takes the file's name, e.g. `app` for
                // `app.db`.
                if this.name.read(cx).value().trim().is_empty()
                    && let Some(stem) = path.file_stem()
                {
                    let stem = stem.to_string_lossy().into_owned();
                    this.name
                        .update(cx, |name, cx| name.set_value(stem, window, cx));
                }
                let path = path.to_string_lossy().into_owned();
                this.file
                    .update(cx, |file, cx| file.set_value(path, window, cx));
                this.errors.file = None;
                this.test = TestStatus::Idle;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The connection described by the form, or the reasons it is not valid.
    fn config(&self, cx: &App) -> Result<ConnectionConfig, FieldErrors> {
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
            errors.name = Some("請輸入名稱");
        }
        if host.is_none() {
            errors.host = Some("請輸入主機");
        }
        if port.is_none() {
            errors.port = Some("請輸入 1–65535");
        }
        if !errors.is_empty() {
            return Err(errors);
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
            ssl_mode: self.ssl_mode,
            color,
            read_only: self.read_only,
            ..self.base.clone()
        })
    }

    /// A SQLite connection: a file, and none of a server's settings.
    fn file_config(&self, cx: &App) -> Result<ConnectionConfig, FieldErrors> {
        let mut errors = FieldErrors::default();
        let name = non_empty(self.name.read(cx).value());
        let file = non_empty(self.file.read(cx).value());
        if name.is_none() {
            errors.name = Some("請輸入名稱");
        }
        if file.is_none() {
            errors.file = Some("請選擇資料庫檔案");
        }
        let (Some(name), Some(file)) = (name, file) else {
            return Err(errors);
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
                self.errors = errors;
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
                            "系統鑰匙圈裡沒有這個連線的密碼，請在密碼欄輸入".into(),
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
                Ok(Ok(info)) if file => {
                    TestStatus::Succeeded(format!("開啟成功 · SQLite {}", info.version).into())
                }
                Ok(Ok(info)) => {
                    TestStatus::Succeeded(format!("連線成功 · 伺服器版本 {}", info.version).into())
                }
                Ok(Err(err)) => TestStatus::Failed(err.to_string().into()),
                Err(err) => TestStatus::Failed(format!("連線測試中斷：{err}").into()),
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

    fn render_test_status(&self, cx: &App) -> Option<AnyElement> {
        let (text, color): (SharedString, Hsla) = match &self.test {
            TestStatus::Idle => return None,
            TestStatus::Testing => ("測試中…".into(), cx.theme().muted_foreground),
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

impl Render for ConnectionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let kind_index = DbKind::ALL.iter().position(|k| *k == self.kind);
        let ssl_index = SslMode::ALL.iter().position(|m| *m == self.ssl_mode);
        let password_index = Some(match self.password_mode {
            PasswordMode::Keyring => 0,
            PasswordMode::AskEveryTime => 1,
        });
        let file = self.kind.is_file();

        v_flex()
            .gap_3()
            .child(
                Form::new()
                    .columns(2)
                    .child(
                        Field::new().label("類型").col_span(2).child(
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
                            .label("名稱")
                            .required(true)
                            .col_span(2)
                            .when_some(self.errors.name, |field, err| field.error(err))
                            .child(Input::new(&self.name).id("connection-name")),
                    )
                    .when(file, |form| {
                        form.child(
                            Field::new()
                                .label("資料庫檔案")
                                .required(true)
                                .col_span(2)
                                .when_some(self.errors.file, |field, err| field.error(err))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Input::new(&self.file).id("connection-file").flex_1(),
                                        )
                                        .child(
                                            Button::new("browse-file")
                                                .outline()
                                                .label("瀏覽…")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.browse(window, cx)
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            Field::new()
                                .label("資料夾")
                                .col_span(2)
                                .child(Select::new(&self.folder).id("connection-folder")),
                        )
                    })
                    .when(!file, |form| {
                        form.child(
                            Field::new()
                                .label("主機")
                                .required(true)
                                .when_some(self.errors.host, |field, err| field.error(err))
                                .child(Input::new(&self.host).id("connection-host")),
                        )
                        .child(
                            Field::new()
                                .label("連接埠")
                                .required(true)
                                .when_some(self.errors.port, |field, err| field.error(err))
                                .child(Input::new(&self.port).id("connection-port")),
                        )
                        .child(
                            Field::new()
                                .label("使用者")
                                .child(Input::new(&self.username).id("connection-username")),
                        )
                        .child(
                            Field::new().label("密碼").child(
                                Input::new(&self.password)
                                    .id("connection-password")
                                    .mask_toggle(),
                            ),
                        )
                        .child(
                            Field::new().label("密碼保存").col_span(2).child(
                                RadioGroup::horizontal("password-mode")
                                    .children(["存在系統鑰匙圈", "每次連線時詢問"])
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
                                .label("預設資料庫")
                                .child(Input::new(&self.database).id("connection-database")),
                        )
                        .child(
                            Field::new()
                                .label("資料夾")
                                .child(Select::new(&self.folder).id("connection-folder")),
                        )
                        .child(
                            Field::new().label("SSL").col_span(2).child(
                                RadioGroup::horizontal("ssl-mode")
                                    .children(SslMode::ALL.map(ssl_label))
                                    .selected_index(ssl_index)
                                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                        this.ssl_mode = SslMode::ALL[*ix];
                                        this.test = TestStatus::Idle;
                                        cx.notify();
                                    })),
                            ),
                        )
                    })
                    .child(
                        Field::new()
                            .label("標籤顏色")
                            .child(Select::new(&self.color)),
                    )
                    .child(
                        Field::new().label_indent(false).items_end().child(
                            Switch::new("read-only")
                                .label("唯讀")
                                .checked(self.read_only)
                                .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                    this.read_only = *checked;
                                    cx.notify();
                                })),
                        ),
                    ),
            )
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
        Some(config) => ("編輯連線", FormMode::Edit(config)),
        None => ("新增連線", FormMode::New(folder)),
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
    open_form(connections, "複製連線", mode, window, cx);
}

fn open_form(
    connections: Entity<Connections>,
    title: &'static str,
    mode: FormMode,
    window: &mut Window,
    cx: &mut App,
) {
    let form = cx.new(|cx| ConnectionForm::new(connections, mode, window, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let state = form.read(cx);
        let testing = matches!(state.test, TestStatus::Testing);
        let saving = state.saving;
        dialog
            .title(title)
            .w(px(DIALOG_WIDTH))
            .child(form.clone())
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("test-connection")
                            .outline()
                            .label("測試連線")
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
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-connection")
                            .primary()
                            .label("儲存")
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
