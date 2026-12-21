//! Asks for a connection's password and connects with it.
//!
//! The dialog stays open until the connection succeeds, showing the server's
//! error after a failed attempt, so a mistyped password is fixed in place.
//! [`ask`] returns the prompt so the caller can learn, when it is released,
//! whether it ended connected or dismissed.

use dataforge_core::ConnectionConfig;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::DialogFooter,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::catalog::Catalog;
use crate::connections::Connections;

const DIALOG_WIDTH: f32 = 420.;

pub struct PasswordPrompt {
    catalog: Entity<Catalog>,
    connections: Entity<Connections>,
    config: ConnectionConfig,
    password: Entity<InputState>,
    /// Shown only when the connection keeps its password in the keyring.
    offer_remember: bool,
    remember: bool,
    connecting: bool,
    connected: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl PasswordPrompt {
    fn new(
        catalog: Entity<Catalog>,
        connections: Entity<Connections>,
        config: ConnectionConfig,
        offer_remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let enter = cx.subscribe_in(&password, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit(window, cx);
            }
        });
        password.update(cx, |input, cx| input.focus(window, cx));
        Self {
            catalog,
            connections,
            config,
            password,
            offer_remember,
            remember: offer_remember,
            connecting: false,
            connected: false,
            error: None,
            _subscriptions: vec![enter],
        }
    }

    /// Whether the prompt ended with the connection open.
    pub fn connected(&self) -> bool {
        self.connected
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connecting {
            return;
        }
        let password = self.password.read(cx).value().to_string();
        let id = self.config.id;
        let remember = self.offer_remember && self.remember;
        self.connecting = true;
        self.error = None;
        cx.notify();

        let attempt = self.catalog.update(cx, |catalog, cx| {
            catalog.connect(id, Some(password.clone()), cx)
        });
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = attempt.await;
            this.update(cx, |this, cx| {
                this.connecting = false;
                match result {
                    Ok(()) => {
                        this.connected = true;
                        if remember {
                            this.connections.update(cx, |connections, cx| {
                                connections.remember_password(id, password, cx)
                            });
                        }
                        window_handle
                            .update(cx, |_, window, cx| window.close_dialog(cx))
                            .ok();
                    }
                    Err(err) => this.error = Some(err),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for PasswordPrompt {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let config = &self.config;
        let target = if config.username.is_empty() {
            format!("{}:{}", config.host, config.port)
        } else {
            format!("{}@{}:{}", config.username, config.host, config.port)
        };
        v_flex()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(target),
            )
            .child(
                Input::new(&self.password)
                    .id("password-prompt-input")
                    .mask_toggle()
                    .disabled(self.connecting),
            )
            .when(self.offer_remember, |this| {
                this.child(
                    Checkbox::new("password-prompt-remember")
                        .label(SharedString::from(t!("password_prompt.remember")))
                        .checked(self.remember)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.remember = *checked;
                            cx.notify();
                        })),
                )
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .id("password-prompt-error")
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
    }
}

/// Ask for `config`'s password in a dialog and connect with it.
pub fn ask(
    catalog: Entity<Catalog>,
    connections: Entity<Connections>,
    config: ConnectionConfig,
    offer_remember: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<PasswordPrompt> {
    let title = SharedString::from(t!("password_prompt.title", name = config.name));
    let prompt =
        cx.new(|cx| PasswordPrompt::new(catalog, connections, config, offer_remember, window, cx));
    window.open_dialog(cx, {
        let prompt = prompt.clone();
        move |dialog, _, cx| {
            let connecting = prompt.read(cx).connecting;
            dialog
                .title(title.clone())
                .w(px(DIALOG_WIDTH))
                .child(prompt.clone())
                // Enter confirms the dialog, which would close it by default;
                // connecting decides when it closes instead.
                .on_ok({
                    let prompt = prompt.clone();
                    move |_, window, cx| {
                        prompt.update(cx, |prompt, cx| prompt.submit(window, cx));
                        false
                    }
                })
                .footer(
                    DialogFooter::new()
                        .child(div().flex_1())
                        .child(
                            Button::new("password-prompt-cancel")
                                .outline()
                                .label(SharedString::from(t!("password_prompt.cancel")))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("password-prompt-connect")
                                .primary()
                                .label(SharedString::from(t!("password_prompt.connect")))
                                .loading(connecting)
                                .disabled(connecting)
                                .on_click({
                                    let prompt = prompt.clone();
                                    move |_, window, cx| {
                                        prompt.update(cx, |prompt, cx| prompt.submit(window, cx))
                                    }
                                }),
                        ),
                )
        }
    });
    prompt
}
