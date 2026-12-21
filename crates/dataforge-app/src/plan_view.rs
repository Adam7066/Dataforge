//! A query plan, shown in a query tab's result area: the steps as a tree
//! with their rows, time or cost, and share of the whole, the selected step's
//! details beside it, and the server's own output one switch away.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use dataforge_driver::{Plan, PlanNode, PlanWarning};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    description_list::DescriptionList,
    h_flex,
    input::{Editor, EditorState},
    list::ListItem,
    progress::Progress,
    resizable::{ResizableState, h_resizable, resizable_panel},
    scroll::ScrollableElement as _,
    tab::{Tab, TabBar},
    tree::{Tree, TreeItem, TreeState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::result_grid::group_digits;

/// How far each level of the tree is indented, as the navigator does.
const TREE_INDENT: f32 = 16.;
const CHEVRON_WIDTH: f32 = 12.;
const LABEL_WIDTH: f32 = 112.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Tree,
    Raw,
}

/// Which measures the plan has, and so which columns to show.
#[derive(Debug, Clone, Copy)]
struct Columns {
    est_rows: bool,
    actual_rows: bool,
    time: bool,
    cost: bool,
    share: bool,
}

pub struct PlanView {
    plan: Arc<Plan>,
    /// Each tree item's path of child indexes into the plan.
    paths: Rc<HashMap<SharedString, Vec<usize>>>,
    total_weight: f64,
    columns: Columns,
    tree: Entity<TreeState>,
    raw: Entity<EditorState>,
    split: Entity<ResizableState>,
    mode: Mode,
    _subscriptions: Vec<Subscription>,
}

impl PlanView {
    pub fn new(plan: Plan, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut paths = HashMap::new();
        let items: Vec<TreeItem> = plan
            .roots
            .iter()
            .enumerate()
            .map(|(ix, root)| tree_item(root, vec![ix], &mut paths))
            .collect();
        let mut has = (false, false);
        plan.walk(&mut |_, node| {
            has.0 |= node.est_rows.is_some();
            has.1 |= node.est_cost.is_some();
        });
        let total_weight = plan.total_weight();
        let columns = Columns {
            est_rows: has.0,
            actual_rows: plan.analyzed,
            time: plan.analyzed,
            cost: !plan.analyzed && has.1,
            share: total_weight > 0.,
        };

        // Open on the step that costs the most, where a reader looks first.
        let heaviest = plan.heaviest().map(|path| path_id(&path));
        let tree = cx.new(|cx| {
            let mut tree = TreeState::new(cx);
            tree.set_items(items, cx);
            if let Some(ix) = heaviest.and_then(|id| tree.index_of(&id)) {
                tree.set_selected_index(Some(ix), cx);
                tree.scroll_to_item(ix, ScrollStrategy::Center);
            }
            tree
        });
        let selected = cx.observe(&tree, |_, _, cx| cx.notify());

        let json = plan.raw.trim_start().starts_with('[');
        let raw = cx.new(|cx| {
            let editor = EditorState::new(window, cx)
                .soft_wrap(false)
                .folding(false)
                .line_number(false)
                .default_value(plan.raw.clone());
            if json {
                editor.language("json")
            } else {
                editor
            }
        });

        Self {
            plan: Arc::new(plan),
            paths: Rc::new(paths),
            total_weight,
            columns,
            tree,
            raw,
            split: cx.new(|_| ResizableState::default()),
            mode: Mode::Tree,
            _subscriptions: vec![selected],
        }
    }

    fn selected(&self, cx: &App) -> Option<&PlanNode> {
        let id = &self.tree.read(cx).selected_item()?.id;
        self.plan.node(self.paths.get(id)?)
    }

    fn render_summary(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let plan = &self.plan;
        let muted = cx.theme().muted_foreground;
        let mut facts: Vec<String> = Vec::new();
        if plan.analyzed {
            if let Some(ms) = plan.execution_ms {
                facts.push(t!("plan_view.execution", time = format_ms(ms)).into_owned());
            }
            if let Some(ms) = plan.planning_ms {
                facts.push(t!("plan_view.planning", time = format_ms(ms)).into_owned());
            }
        } else {
            if let Some(cost) = plan.roots.first().and_then(|root| root.est_cost) {
                facts.push(t!("plan_view.estimated_cost", cost = format_cost(cost)).into_owned());
            }
            facts.push(t!("plan_view.estimated_only").into_owned());
        }
        let warnings = plan.warning_count();
        let mode = self.mode;

        h_flex()
            .gap_3()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .text_xs()
            .text_color(muted)
            .child(div().child(facts.join(" · ")))
            .when(warnings > 0, |this| {
                this.child(
                    h_flex()
                        .gap_1()
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .text_color(cx.theme().warning),
                        )
                        .child(if warnings == 1 {
                            t!("plan_view.warning_one")
                        } else {
                            t!("plan_view.warnings", count = warnings)
                        }),
                )
            })
            .child(div().flex_1())
            .when(mode == Mode::Raw, |this| {
                let raw = plan.raw.clone();
                this.child(
                    Button::new("plan-copy")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label(t!("plan_view.copy"))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(raw.clone()))
                        }),
                )
            })
            .child(
                TabBar::new("plan-mode")
                    .segmented()
                    .xsmall()
                    .selected_index(match mode {
                        Mode::Tree => 0,
                        Mode::Raw => 1,
                    })
                    .child(Tab::new().label(t!("plan_view.plan_tab")))
                    .child(Tab::new().label(t!("plan_view.raw_tab")))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        this.mode = if *ix == 0 { Mode::Tree } else { Mode::Raw };
                        cx.notify();
                    })),
            )
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let columns = self.columns;
        let plan = self.plan.clone();
        let paths = self.paths.clone();
        let total = self.total_weight;
        let muted = cx.theme().muted_foreground;

        let header = h_flex()
            .gap_2()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .text_xs()
            .text_color(muted)
            .child(div().flex_1().child(t!("plan_view.step")))
            .when(columns.est_rows, |this| {
                this.child(number_cell(Some(t!("plan_view.est_rows").into_owned())))
            })
            .when(columns.actual_rows, |this| {
                this.child(number_cell(Some(t!("plan_view.actual_rows").into_owned())))
            })
            .when(columns.time, |this| {
                this.child(number_cell(Some(t!("plan_view.self_time").into_owned())))
            })
            .when(columns.cost, |this| {
                this.child(number_cell(Some(t!("plan_view.self_cost").into_owned())))
            })
            .when(columns.share, |this| {
                this.child(
                    share_cell().child(div().w_full().text_right().child(t!("plan_view.share"))),
                )
            });

        let rows = Tree::new(&self.tree, move |_, entry, _, _, cx| {
            let id = entry.item().id.clone();
            let node = paths.get(&id).and_then(|path| plan.node(path));
            let theme = cx.theme();
            let (muted, warning) = (theme.muted_foreground, theme.warning);
            let chevron = match (entry.is_folder(), entry.is_expanded()) {
                (false, _) => div().w(px(CHEVRON_WIDTH)).into_any_element(),
                (true, true) => Icon::new(IconName::ChevronDown).xsmall().into_any_element(),
                (true, false) => Icon::new(IconName::ChevronRight)
                    .xsmall()
                    .into_any_element(),
            };
            let mut row = h_flex().w_full().gap_2().child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(chevron)
                    .when(node.is_some_and(|n| !n.warnings.is_empty()), |this| {
                        this.child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .text_color(warning),
                        )
                    })
                    .child(div().flex_none().child(entry.item().label.clone()))
                    .when_some(node.and_then(target), |this, target| {
                        this.child(div().min_w_0().truncate().text_color(muted).child(target))
                    }),
            );
            if let Some(node) = node {
                let weight = if plan.analyzed {
                    node.self_ms()
                } else {
                    node.self_cost()
                };
                row = row
                    .when(columns.est_rows, |this| {
                        this.child(number_cell(node.est_rows.map(format_rows)))
                    })
                    .when(columns.actual_rows, |this| {
                        this.child(number_cell(node.actual_rows.map(|rows| {
                            match node.loops.filter(|loops| *loops > 1) {
                                Some(loops) => format!("{} ×{loops}", format_rows(rows)),
                                None => format_rows(rows),
                            }
                        })))
                    })
                    .when(columns.time, |this| {
                        this.child(number_cell(node.self_ms().map(format_ms)))
                    })
                    .when(columns.cost, |this| {
                        this.child(number_cell(node.self_cost().map(format_cost)))
                    })
                    .when(columns.share, |this| {
                        let share = weight.map_or(0., |w| w / total * 100.);
                        this.child(
                            share_cell()
                                .child(
                                    Progress::new(ElementId::Name(format!("{id}-share").into()))
                                        .xsmall()
                                        .flex_1()
                                        .value(share as f32)
                                        .accessibility_label(t!("plan_view.share")),
                                )
                                .child(
                                    div()
                                        .w_12()
                                        .flex_none()
                                        .text_right()
                                        .text_color(muted)
                                        .child(format_share(share)),
                                ),
                        )
                    });
            }
            ListItem::new(id)
                .pl(px(TREE_INDENT * entry.depth() as f32) + px(8.))
                .child(row)
        });

        v_flex()
            .size_full()
            .child(header)
            .child(div().flex_1().min_h_0().text_sm().child(rows))
    }

    fn render_details(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let Some(node) = self.selected(cx) else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(muted)
                .child(t!("plan_view.select_step"))
                .into_any_element();
        };

        let measures = [
            (t!("plan_view.table"), node.relation.clone()),
            (t!("plan_view.index"), node.index.clone()),
            (t!("plan_view.est_rows"), node.est_rows.map(format_rows)),
            (
                t!("plan_view.actual_rows"),
                node.actual_rows.map(format_rows),
            ),
            (t!("plan_view.loops"), node.loops.map(group_digits)),
            (t!("plan_view.self_time"), node.self_ms().map(format_ms)),
            (t!("plan_view.total_time"), node.actual_ms.map(format_ms)),
            (
                t!("plan_view.self_cost"),
                node.self_cost()
                    .filter(|_| !self.plan.analyzed)
                    .map(format_cost),
            ),
            (t!("plan_view.total_cost"), node.est_cost.map(format_cost)),
        ];
        let list = measures
            .into_iter()
            .filter_map(|(label, value)| Some((label.into_owned(), value?)))
            // The server's own words, under its own names.
            .chain(node.details.iter().cloned())
            .fold(
                DescriptionList::horizontal()
                    .columns(1)
                    .label_width(px(LABEL_WIDTH)),
                |list, (label, value)| list.item(label, value, 1),
            );

        v_flex()
            .id("plan-details")
            .size_full()
            .p_3()
            .gap_3()
            .child(
                div()
                    .text_base()
                    .whitespace_normal()
                    .child(node.operation.clone()),
            )
            .children(node.warnings.iter().map(|warning| {
                h_flex()
                    .items_start()
                    .gap_2()
                    .text_sm()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(cx.theme().warning),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(describe(warning)),
                    )
            }))
            .child(list)
            .overflow_y_scrollbar()
            .into_any_element()
    }
}

/// The relation and index a step reads, after its name.
fn target(node: &PlanNode) -> Option<String> {
    match (&node.relation, &node.index) {
        (Some(relation), Some(index)) => Some(format!("{relation} · {index}")),
        (Some(relation), None) => Some(relation.clone()),
        (None, Some(index)) => Some(index.clone()),
        (None, None) => None,
    }
}

fn tree_item(
    node: &PlanNode,
    path: Vec<usize>,
    paths: &mut HashMap<SharedString, Vec<usize>>,
) -> TreeItem {
    let id = path_id(&path);
    let children: Vec<TreeItem> = node
        .children
        .iter()
        .enumerate()
        .map(|(ix, child)| {
            let mut child_path = path.clone();
            child_path.push(ix);
            tree_item(child, child_path, paths)
        })
        .collect();
    paths.insert(id.clone(), path);
    TreeItem::new(id, node.operation.clone())
        .children(children)
        .expanded(true)
}

/// A tree item id for the step at `path`: stable for as long as the plan.
fn path_id(path: &[usize]) -> SharedString {
    let parts: Vec<String> = path.iter().map(ToString::to_string).collect();
    format!("plan-{}", parts.join(".")).into()
}

fn number_cell(text: Option<String>) -> Div {
    div()
        .w_20()
        .flex_none()
        .text_right()
        .truncate()
        .children(text)
}

fn share_cell() -> Div {
    h_flex().w_40().flex_none().gap_2()
}

/// What a warning means and what to try, in a sentence.
fn describe(warning: &PlanWarning) -> String {
    match warning {
        PlanWarning::FullScan => t!("plan_view.warning.full_scan").into_owned(),
        PlanWarning::RowMisestimate { estimated, actual } => t!(
            "plan_view.warning.row_misestimate",
            estimated = format_rows(*estimated),
            actual = format_rows(*actual)
        )
        .into_owned(),
        PlanWarning::SortOnDisk => t!("plan_view.warning.sort_on_disk").into_owned(),
        PlanWarning::TempBTree => t!("plan_view.warning.temp_btree").into_owned(),
        PlanWarning::Filesort => t!("plan_view.warning.filesort").into_owned(),
        PlanWarning::TempTable => t!("plan_view.warning.temp_table").into_owned(),
    }
}

fn format_rows(rows: f64) -> String {
    group_digits(rows.round().max(0.) as u64)
}

fn format_ms(ms: f64) -> String {
    if ms >= 1000. {
        format!("{:.2} s", ms / 1000.)
    } else if ms >= 10. {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.3} ms")
    }
}

fn format_cost(cost: f64) -> String {
    if cost >= 100. {
        group_digits(cost.round() as u64)
    } else if cost >= 1. || cost == 0. {
        format!("{cost:.2}")
    } else {
        // MariaDB's costs are fractions of one; keep their first digits.
        let text = format!("{cost:.4}");
        text.trim_end_matches('0').to_owned()
    }
}

fn format_share(share: f64) -> String {
    if share > 0. && share < 1. {
        "<1%".into()
    } else {
        format!("{share:.0}%")
    }
}

impl Render for PlanView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.mode {
            Mode::Raw => div()
                .size_full()
                .child(
                    Editor::new(&self.raw)
                        .readonly(true)
                        .bordered(false)
                        .h_full(),
                )
                .into_any_element(),
            Mode::Tree => h_resizable("plan-split")
                .with_state(&self.split)
                .child(resizable_panel().child(self.render_tree(cx)))
                .child(
                    resizable_panel()
                        .size(px(320.))
                        .size_range(px(200.)..Pixels::MAX)
                        .child(
                            div()
                                .size_full()
                                .border_l_1()
                                .border_color(cx.theme().border)
                                .child(self.render_details(cx)),
                        ),
                )
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(self.render_summary(cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use dataforge_driver::PlanNode;
    use gpui_kit::SharedString;

    use super::{format_cost, format_ms, format_rows, format_share, tree_item};

    #[test]
    fn numbers_read_well() {
        assert_eq!(format_ms(0.0123), "0.012 ms");
        assert_eq!(format_ms(12.34), "12.3 ms");
        assert_eq!(format_ms(2500.), "2.50 s");
        assert_eq!(format_cost(17.956), "17.96");
        assert_eq!(format_cost(12345.6), "12,346");
        assert_eq!(format_cost(0.0110178), "0.011");
        assert_eq!(format_cost(0.0017), "0.0017");
        assert_eq!(format_cost(0.), "0.00");
        assert_eq!(format_rows(2999.6), "3,000");
        assert_eq!(format_share(0.4), "<1%");
        assert_eq!(format_share(0.), "0%");
        assert_eq!(format_share(71.6), "72%");
    }

    #[test]
    fn items_are_found_by_path() {
        let node = PlanNode {
            operation: "Hash Join".into(),
            children: vec![PlanNode::default(), PlanNode::default()],
            ..PlanNode::default()
        };
        let mut paths = HashMap::new();
        let item = tree_item(&node, vec![0], &mut paths);
        assert_eq!(item.id.as_ref(), "plan-0");
        assert_eq!(
            paths.get(&SharedString::from("plan-0.1")),
            Some(&vec![0, 1])
        );
        assert_eq!(paths.len(), 3);
    }
}
