//! The export dialog: what is exported, the format and its options, and the
//! columns; then the save panel. The options picked last are offered again
//! until the app quits.

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::DialogFooter,
    form::{Field, Form},
    h_flex,
    radio::RadioGroup,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::export::{self, Format, LineEnd, Options, Separator};

/// Called with the options, the indexes of the picked columns and the path
/// the user chose.
pub type ExportHandler = Rc<dyn Fn(Options, Vec<usize>, PathBuf, &mut Window, &mut App)>;

pub struct Request {
    pub title: SharedString,
    /// Which rows are exported, in a sentence.
    pub scope: SharedString,
    /// Every column, and whether it starts picked.
    pub columns: Vec<(String, bool)>,
    /// The file name the save panel suggests, without its extension.
    pub file_name: String,
    pub on_export: ExportHandler,
}

struct LastOptions(Options);

impl Global for LastOptions {}

const FORMATS: [Format; 2] = [Format::Csv, Format::Json];
const SEPARATORS: [Separator; 3] = [Separator::Comma, Separator::Tab, Separator::Semicolon];
const LINE_ENDS: [LineEnd; 2] = [LineEnd::Lf, LineEnd::CrLf];

fn position<T: PartialEq>(all: &[T], value: T) -> Option<usize> {
    all.iter().position(|v| *v == value)
}

struct ExportDialog {
    scope: SharedString,
    options: Options,
    columns: Vec<(String, bool)>,
    /// The column list is shown; until then a line sums it up.
    show_columns: bool,
}

impl ExportDialog {
    fn picked(&self) -> Vec<usize> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(_, (_, picked))| *picked)
            .map(|(ix, _)| ix)
            .collect()
    }

    fn set_options(&mut self, change: impl FnOnce(&mut Options), cx: &mut Context<Self>) {
        change(&mut self.options);
        cx.notify();
    }

    fn render_columns(&self, cx: &mut Context<Self>) -> AnyElement {
        let all = self.columns.len();
        let picked = self.columns.iter().filter(|(_, picked)| *picked).count();
        let summary = if all == 1 && picked == 1 {
            t!("export.columns_one")
        } else if picked == all {
            t!("export.columns_all", count = all)
        } else {
            t!("export.columns_some", picked = picked, count = all)
        };
        let open = self.show_columns;
        // The summary row folds the list away and back.
        let toggle = Button::new("export-columns-toggle")
            .ghost()
            .w_full()
            .rounded_none()
            .accessibility_label(SharedString::from(summary.clone()))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_sm()
                    .child(div().flex_1().child(summary))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .small()
                        .text_color(cx.theme().muted_foreground),
                    ),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_columns = !this.show_columns;
                cx.notify();
            }));
        let panel = v_flex()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .overflow_hidden()
            .child(toggle);
        if !open {
            return panel.into_any_element();
        }
        let header = h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .border_t_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Checkbox::new("export-columns-all")
                    .small()
                    .label(SharedString::from(t!("export.all_columns")))
                    .checked(picked == all && all > 0)
                    .indeterminate(picked > 0 && picked < all)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        for (_, picked) in &mut this.columns {
                            *picked = *checked;
                        }
                        cx.notify();
                    })),
            );
        let rows = self
            .columns
            .iter()
            .enumerate()
            .map(|(ix, (name, picked))| {
                let picked = *picked;
                // The name beside the checkbox rather than in its label, so a
                // long one scrolls with the list instead of being cut; a click
                // anywhere on the row toggles it.
                h_flex()
                    .id(("export-column", ix))
                    .flex_none()
                    .gap_2()
                    .px_2()
                    .py_0p5()
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .text_sm()
                    .child(
                        Checkbox::new(("export-column-check", ix))
                            .small()
                            .checked(picked)
                            .accessibility_label(SharedString::from(name.clone())),
                    )
                    .child(name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some((_, picked)) = this.columns.get_mut(ix) {
                            *picked = !*picked;
                        }
                        cx.notify();
                    }))
            })
            .collect::<Vec<_>>();
        panel
            .child(header)
            .child(
                v_flex()
                    .id("export-column-list")
                    .max_h(rems(12.))
                    .py_1()
                    .children(rows)
                    .overflow_y_scrollbar(),
            )
            .into_any_element()
    }
}

impl Render for ExportDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let options = self.options;
        let csv = options.format == Format::Csv;
        let form = Form::new()
            .child(
                Field::new()
                    .label(SharedString::from(t!("export.format")))
                    .child(
                        RadioGroup::horizontal("export-format")
                            .children(["CSV", "JSON"])
                            .selected_index(position(&FORMATS, options.format))
                            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                this.set_options(|o| o.format = FORMATS[*ix], cx)
                            })),
                    ),
            )
            .when(csv, |form| {
                form.child(
                    Field::new()
                        .label(SharedString::from(t!("export.separator")))
                        .child(
                            RadioGroup::horizontal("export-separator")
                                .children(
                                    [t!("export.comma"), t!("export.tab"), t!("export.semicolon")]
                                        .map(SharedString::from),
                                )
                                .selected_index(position(&SEPARATORS, options.separator))
                                .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                    this.set_options(|o| o.separator = SEPARATORS[*ix], cx)
                                })),
                        ),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("export.line_end")))
                        .description(SharedString::from(t!("export.line_end_help")))
                        .child(
                            RadioGroup::horizontal("export-line-end")
                                .children(["LF", "CRLF"])
                                .selected_index(position(&LINE_ENDS, options.line_end))
                                .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                    this.set_options(|o| o.line_end = LINE_ENDS[*ix], cx)
                                })),
                        ),
                )
                .child(
                    Field::new()
                        .label(SharedString::from(t!("export.file")))
                        .child(
                            v_flex()
                                .gap_2()
                                .child(
                                    Checkbox::new("export-header")
                                        .label(SharedString::from(t!("export.header")))
                                        .checked(options.header)
                                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                            this.set_options(|o| o.header = *checked, cx)
                                        })),
                                )
                                .child(
                                    Checkbox::new("export-bom")
                                        .label(SharedString::from(t!("export.bom")))
                                        .checked(options.bom)
                                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                            this.set_options(|o| o.bom = *checked, cx)
                                        })),
                                ),
                        ),
                )
            })
            .child(
                Field::new()
                    .label(SharedString::from(t!("export.columns")))
                    .child(self.render_columns(cx)),
            );
        v_flex()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.scope.clone()),
            )
            .child(form)
    }
}

pub fn open(request: Request, window: &mut Window, cx: &mut App) {
    let options = cx
        .try_global::<LastOptions>()
        .map(|last| last.0)
        .unwrap_or_default();
    let Request {
        title,
        scope,
        columns,
        file_name,
        on_export,
    } = request;
    let view = cx.new(|_| ExportDialog {
        scope,
        options,
        columns,
        show_columns: false,
    });
    let file_name: SharedString = file_name.into();
    window.open_dialog(cx, move |dialog, window, cx| {
        let rem = window.rem_size();
        let width = (rem * 30.).min(window.viewport_size().width - rem * 2.);
        let nothing_picked = view.read(cx).picked().is_empty();
        let view = view.clone();
        let file_name = file_name.clone();
        let on_export = on_export.clone();
        dialog
            .title(title.clone())
            .w(width)
            .child(view.clone())
            .footer(
                DialogFooter::new()
                    .child(div().flex_1())
                    .child(
                        Button::new("export-cancel")
                            .outline()
                            .label(t!("export.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("export-confirm")
                            .primary()
                            .label(t!("export.confirm"))
                            .disabled(nothing_picked)
                            .on_click(move |_, window, cx| {
                                let (options, picked) = {
                                    let dialog = view.read(cx);
                                    (dialog.options, dialog.picked())
                                };
                                cx.set_global(LastOptions(options));
                                window.close_dialog(cx);
                                let file_name = file_name.clone();
                                let on_export = on_export.clone();
                                window
                                    .spawn(cx, async move |cx| {
                                        let Some(path) =
                                            export::ask_path(&file_name, options.format, cx).await
                                        else {
                                            return;
                                        };
                                        cx.update(|window, cx| {
                                            on_export(options, picked, path, window, cx)
                                        })
                                        .ok();
                                    })
                                    .detach();
                            }),
                    ),
            )
    });
}
