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
                facts.push(format!("執行 {}", format_ms(ms)));
            }
            if let Some(ms) = plan.planning_ms {
                facts.push(format!("規劃 {}", format_ms(ms)));
            }
        } else {
            if let Some(cost) = plan.roots.first().and_then(|root| root.est_cost) {
                facts.push(format!("預估成本 {}", format_cost(cost)));
            }
            facts.push("預估，未執行".into());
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
                        .child(format!("{warnings} 個警示")),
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
                        .label("複製")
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
                    .child(Tab::new().label("計畫"))
                    .child(Tab::new().label("原始輸出"))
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
            .child(div().flex_1().child("步驟"))
            .when(columns.est_rows, |this| {
                this.child(number_cell(Some("預估列數".into())))
            })
            .when(columns.actual_rows, |this| {
                this.child(number_cell(Some("實際列數".into())))
            })
            .when(columns.time, |this| {
                this.child(number_cell(Some("自身耗時".into())))
            })
            .when(columns.cost, |this| {
                this.child(number_cell(Some("自身成本".into())))
            })
            .when(columns.share, |this| {
                this.child(share_cell().child(div().w_full().text_right().child("佔比")))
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
                                        .accessibility_label("佔比"),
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
                .child("選取步驟以檢視詳細資訊")
                .into_any_element();
        };

        let measures = [
            ("資料表", node.relation.clone()),
            ("索引", node.index.clone()),
            ("預估列數", node.est_rows.map(format_rows)),
            ("實際列數", node.actual_rows.map(format_rows)),
            ("迴圈次數", node.loops.map(group_digits)),
            ("自身耗時", node.self_ms().map(format_ms)),
            ("累計耗時", node.actual_ms.map(format_ms)),
            (
                "自身成本",
                node.self_cost()
                    .filter(|_| !self.plan.analyzed)
                    .map(format_cost),
            ),
            ("累計成本", node.est_cost.map(format_cost)),
        ];
        let list = measures
            .into_iter()
            .filter_map(|(label, value)| Some((label.to_owned(), value?)))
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
        PlanWarning::FullScan => {
            "全表掃描：逐列讀取整張資料表。如果只需要其中一部分，可以在篩選條件的欄位上建立索引。"
                .into()
        }
        PlanWarning::RowMisestimate { estimated, actual } => format!(
            "列數估計偏差：預估 {} 列，實際 {} 列。統計資訊可能過期，可以先執行 ANALYZE 再查看計畫。",
            format_rows(*estimated),
            format_rows(*actual)
        ),
        PlanWarning::SortOnDisk => {
            "排序寫入磁碟：要排序的資料超出 work_mem，改用暫存檔，速度較慢。".into()
        }
        PlanWarning::TempBTree => {
            "使用暫存 B-tree：沒有索引能提供需要的順序，SQLite 另外排序或分組。".into()
        }
        PlanWarning::Filesort => {
            "額外排序（filesort）：沒有索引能提供需要的順序，伺服器另外排序。資料量大時，可以考慮在排序欄位上建立索引。"
                .into()
        }
        PlanWarning::TempTable => {
            "使用暫存表：分組、去除重複或排序時另外建立暫存表。資料量大時可能寫入磁碟。".into()
        }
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
