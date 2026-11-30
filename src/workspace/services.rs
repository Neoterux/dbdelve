//! The Services dock: a panel under the editor, as DataGrip's Services tool
//! window is, with the live sessions as a tree on the left and what the
//! selected one is doing on the right.
//!
//! The tree is `crate::services`, built from the profiles every frame the
//! dock is drawn; this module reads the profiles into it, draws it, and
//! routes a click or a menu entry into what the tab strip and the palette
//! already do. Nothing here opens, runs or closes anything of its own.

mod toolbar;

use std::collections::HashSet;

use gpui::{Entity, MouseButton, SharedString};
use gpui_component::{menu::ContextMenuExt as _, resizable::v_resizable};

use super::*;
use crate::{
    icons::saved_query_icon,
    services::{self as model, NodeId},
    ui::{Status, row_icon_tinted, status_dot},
};

/// What the dock holds between frames: whether it is up, where its edges
/// were dragged to, which rows are folded and which is selected. Kept for
/// the session only, as the sidebar's fold is: a dock put away is a thing
/// done for the next minute, not a preference.
pub(crate) struct ServicesDock {
    pub(crate) open: bool,
    /// The editor above and the dock below. Holds the dock's height while it
    /// is put away, so it comes back as tall as it was left.
    pub(crate) split: Entity<ResizableState>,
    /// The tree beside the detail pane.
    pub(crate) panes: Entity<ResizableState>,
    pub(crate) collapsed: HashSet<NodeId>,
    pub(crate) selected: Option<NodeId>,
    /// The eye toggle: list connections that are not connected but have tabs
    /// open, dimmed. Off by default, as the dock lists what is running.
    pub(crate) show_idle: bool,
}

impl ServicesDock {
    pub(crate) fn new(cx: &mut Context<Workspace>) -> Self {
        Self {
            open: false,
            split: cx.new(|_| ResizableState::default()),
            panes: cx.new(|_| ResizableState::default()),
            collapsed: HashSet::new(),
            selected: None,
            show_idle: false,
        }
    }
}

/// A row's name for the tests to find it by.
fn selector(id: &NodeId) -> String {
    match id {
        NodeId::Root => "services-root".to_string(),
        NodeId::Group(None) => "services-group".to_string(),
        NodeId::Group(Some(name)) => format!("services-group-{name}"),
        NodeId::Connection(profile) => format!("services-connection-{profile}"),
        NodeId::Console { profile, tab } => format!("services-console-{profile}-{tab}"),
    }
}

impl Workspace {
    pub(crate) fn toggle_services(
        &mut self,
        _: &ToggleServices,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Nothing in the dock takes the keyboard, so putting it away never
        // takes the window's dispatch path with it.
        self.services.open = !self.services.open;
        cx.notify();
    }

    /// Every profile as the tree is told about it: its state, and its query
    /// tabs in strip order under the names their chips show.
    pub(crate) fn services_listed(&self) -> Vec<model::Listed> {
        let files: Vec<&std::path::Path> = self
            .profiles
            .iter()
            .flat_map(|profile| &profile.session.queries)
            .filter_map(|tab| tab.file.as_ref())
            .map(|file| file.path.as_path())
            .collect();
        self.profiles
            .iter()
            .map(|profile| {
                let session = &profile.session;
                let unsaved: Vec<u64> = session
                    .queries
                    .iter()
                    .filter(|tab| tab.file.is_none())
                    .map(|tab| tab.id)
                    .collect();
                let consoles = session
                    .strip_tabs()
                    .into_iter()
                    .filter_map(|tab| match tab {
                        Tab::Query(id) => session.queries.iter().find(|query| query.id == id),
                        Tab::Object(_) => None,
                    })
                    .filter_map(|tab| {
                        let title = match &tab.file {
                            Some(file) => {
                                crate::explorer::file_label(&file.path, files.iter().copied())
                            }
                            None => {
                                model::unsaved_label(unsaved.iter().position(|id| *id == tab.id)?)
                            }
                        };
                        Some(model::Console {
                            tab: tab.id,
                            title,
                            bound: tab.binding.as_ref().map(|bound| bound.database.clone()),
                            in_transaction: profile.transaction_open_for(Tab::Query(tab.id)),
                        })
                    })
                    .collect();
                model::Listed {
                    id: profile.id.clone(),
                    name: profile.name.clone(),
                    engine: profile.config.target().label(),
                    color: profile.color,
                    connected: matches!(profile.state, ProfileState::Connected(_)),
                    consoles,
                    tx: model::Tx {
                        supported: profile.config.engine().begins_transaction().is_some(),
                        auto_commit: profile.auto_commit,
                        open: profile.in_transaction,
                        failed: profile.transaction_failed(),
                    },
                    in_transaction: profile.any_transaction_open(),
                }
            })
            .collect()
    }

    fn services_tree(&self) -> model::Node {
        model::tree(
            &self.projects,
            &self.services_listed(),
            self.services.show_idle,
        )
    }

    /// A row was clicked: it becomes the selection, and a console's tab
    /// comes to the front as a click on its chip would bring it.
    fn click_service(&mut self, id: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        self.services.selected = Some(id.clone());
        if let NodeId::Console { profile, tab } = id
            && let Some(index) = self.profile_index(&profile)
        {
            self.activate_chip(index, Tab::Query(tab), window, cx);
        }
        cx.notify();
    }

    fn fold_service(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if !self.services.collapsed.remove(&id) {
            self.services.collapsed.insert(id);
        }
        cx.notify();
    }

    /// A console's Close: the chip's own close, with its guard on unapplied
    /// edits and unsaved files.
    fn close_console(
        &mut self,
        profile: &str,
        tab: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.profile_index(profile) {
            self.close_chip(index, Tab::Query(tab), window, cx);
        }
    }

    /// A connection's Disconnect: Disconnect acts on the connection in front,
    /// so this one is brought forward first, as a chip of it would be.
    fn disconnect_service(&mut self, profile: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.profile_index(profile) else {
            return;
        };
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        self.disconnect(&Disconnect, window, cx);
    }

    fn profile_index(&self, id: &str) -> Option<usize> {
        self.profiles.iter().position(|profile| profile.id == id)
    }

    /// `content` with the dock under it while the dock is up.
    pub(crate) fn with_services(&self, content: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        if !self.services.open {
            return content;
        }
        v_resizable("services-split")
            .with_state(&self.services.split)
            .child(resizable_panel().child(content))
            .child(
                resizable_panel()
                    .size(px(layout::SERVICES_DEFAULT_HEIGHT))
                    .size_range(px(layout::SERVICES_MIN_HEIGHT)..px(layout::SERVICES_MAX_HEIGHT))
                    // Kept at its height when the window changes size: the
                    // editor above is what gives way.
                    .flex_none()
                    .fixed()
                    .child(self.render_services(cx)),
            )
            .into_any_element()
    }

    fn render_services(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *theme(cx);
        let root = self.services_tree();
        let selected = self.services.selected.as_ref().and_then(|id| root.find(id));
        let rows = model::rows(&root, &self.services.collapsed);
        let tree = div()
            .id("services-tree")
            .size_full()
            .flex()
            .flex_col()
            .py(px(layout::SPACE_XS))
            .overflow_y_scroll()
            .children(
                rows.into_iter()
                    .enumerate()
                    .map(|(index, row)| self.render_service_row(index, row, selected, cx)),
            );
        div()
            .debug_selector(|| "services-dock".into())
            .size_full()
            .flex()
            .flex_col()
            .bg(t.panel)
            .child(self.render_services_toolbar(cx))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("services-panes")
                        .with_state(&self.services.panes)
                        .child(
                            resizable_panel()
                                .size(px(layout::SERVICES_TREE_WIDTH))
                                .size_range(px(layout::SERVICES_TREE_MIN_WIDTH)..gpui::Pixels::MAX)
                                .flex_none()
                                .fixed()
                                .child(tree),
                        )
                        .child(resizable_panel().child(self.render_services_detail(selected, cx))),
                ),
            )
            .into_any_element()
    }

    /// The bar over the dock: its title, then the dock's own actions (new
    /// console, show or hide idle connections, jump to the tab, expand and
    /// collapse all; a console's transaction controls go here too).
    fn render_services_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *theme(cx);
        div()
            .debug_selector(|| "services-toolbar".into())
            .w_full()
            .h(px(layout::chrome(layout::TAB_HEIGHT)))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .px(px(layout::SPACE_SM))
            .border_b_1()
            .border_color(t.border)
            .child(row_icon(t, icon::SERVICES))
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_muted)
                    .child("Services"),
            )
            .child(self.render_services_actions(cx))
            .child(div().flex_1())
            .child(self.render_services_tx(cx))
            .into_any_element()
    }

    fn render_service_row(
        &self,
        index: usize,
        row: model::Row,
        selected: Option<&model::Node>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = *theme(cx);
        let density = self.settings.density;
        let workspace = cx.entity().downgrade();
        let is_selected = selected.is_some_and(|node| node.id == row.id);
        let name = selector(&row.id);
        let marker = row
            .in_transaction
            .then(|| super::services_tx::tx_marker(t, format!("services-tx-marker-{name}")));
        let lead = self.service_icon(&row.id, row.color, t);
        let chevron = row.expanded.map(|open| {
            let (fold, id) = (workspace.clone(), row.id.clone());
            div()
                .id(SharedString::from(format!("services-fold-{index}")))
                .debug_selector({
                    let name = format!("services-fold-{name}");
                    move || name
                })
                .flex_none()
                .child(row_icon(
                    t,
                    match open {
                        true => icon::CHEVRON_DOWN,
                        false => icon::CHEVRON_RIGHT,
                    },
                ))
                .on_click(move |_, _, cx| {
                    // Or the row underneath takes the click as a selection.
                    cx.stop_propagation();
                    _ = fold.update(cx, |workspace, cx| workspace.fold_service(id.clone(), cx));
                })
        });
        let status = match &row.id {
            NodeId::Connection(profile) => self
                .profiles
                .iter()
                .find(|found| found.id == *profile)
                .map(|found| Status::from(&found.state)),
            _ => None,
        };
        let (click, press, menu) = (workspace.clone(), workspace.clone(), workspace);
        let (click_id, press_id, menu_id) = (row.id.clone(), row.id.clone(), row.id.clone());
        ListItem::new(SharedString::from(format!("services-row-{index}")))
            .debug_selector(move || name)
            .selected(is_selected)
            .mx(px(layout::SPACE_XS))
            .rounded(px(layout::RADIUS_CONTROL))
            // The connection's fill, as its sidebar row wears it; the
            // selection and the hover are drawn over it.
            .when_some(row.color, |item, color| item.bg(color.fill()))
            .h(px(layout::chrome(density.row_height())))
            .text_size(px(layout::chrome(layout::TEXT_MD)))
            .text_color(match row.idle {
                true => t.text_muted,
                false => t.text,
            })
            // A row with no chevron still starts its icon where a sibling's
            // chevron would end, so the labels of one level line up.
            .pl(px(layout::SPACE_SM
                + row.depth as f32 * density.indent()
                + match chevron {
                    Some(_) => 0.,
                    None => layout::chrome(layout::ICON_SIZE) + layout::SPACE_XS,
                }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .min_w_0()
                    .flex_1()
                    .children(chevron)
                    .child(lead)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(row.label),
                    )
                    .children(marker)
                    .children(status.map(|status| status_dot(t, status))),
            )
            .on_click(move |_, window, cx| {
                _ = click.update(cx, |workspace, cx| {
                    workspace.click_service(click_id.clone(), window, cx)
                });
            })
            // A right click picks the row first, as a left one does, so the
            // detail pane says what the menu acts on.
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                _ = press.update(cx, |workspace, cx| {
                    workspace.services.selected = Some(press_id.clone());
                    cx.notify();
                });
            })
            .context_menu(move |popup, _, _| match &menu_id {
                NodeId::Console { profile, tab } => {
                    let (workspace, profile, tab) = (menu.clone(), profile.clone(), *tab);
                    popup.item(PopupMenuItem::new("Close").on_click(move |_, window, cx| {
                        _ = workspace.update(cx, |workspace, cx| {
                            workspace.close_console(&profile, tab, window, cx)
                        });
                    }))
                }
                NodeId::Connection(profile) => {
                    let (workspace, profile) = (menu.clone(), profile.clone());
                    popup.item(
                        PopupMenuItem::new("Disconnect").on_click(move |_, window, cx| {
                            _ = workspace.update(cx, |workspace, cx| {
                                workspace.disconnect_service(&profile, window, cx)
                            });
                        }),
                    )
                }
                NodeId::Root | NodeId::Group(_) => popup,
            })
            .into_any_element()
    }

    /// What a row leads with: the folder of a group, a connection's logo in
    /// its colour, and a console in the glyph its chip wears.
    fn service_icon(&self, id: &NodeId, color: Option<ConnectionColor>, t: Theme) -> AnyElement {
        let profile_of = |id: &str| self.profiles.iter().find(|profile| profile.id == id);
        match id {
            NodeId::Root => row_icon(t, icon::DATABASE).into_any_element(),
            NodeId::Group(_) => row_icon(t, icon::PROJECT).into_any_element(),
            NodeId::Connection(profile) => match profile_of(profile) {
                Some(profile) => {
                    row_icon_tinted(t, profile.config.target().logo(), color).into_any_element()
                }
                None => row_icon(t, icon::DATABASE).into_any_element(),
            },
            NodeId::Console { profile, tab } => {
                let file = profile_of(profile)
                    .and_then(|profile| {
                        let query = profile.session.queries.iter().find(|q| q.id == *tab)?;
                        Some((profile, query.file.is_some()))
                    })
                    .filter(|(_, file)| *file);
                match file {
                    Some((profile, _)) => {
                        row_icon(t, saved_query_icon(profile.config.engine().syntax()))
                            .into_any_element()
                    }
                    None => row_icon(t, icon::SCRATCH_QUERY).into_any_element(),
                }
            }
        }
    }

    /// The right half of the dock: what the selected row is. A console's is
    /// its Output; a connection's is every one of its consoles' at once.
    fn render_services_detail(
        &self,
        selected: Option<&model::Node>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = *theme(cx);
        let pane = div()
            .debug_selector(|| "services-detail".into())
            .size_full()
            .flex()
            .flex_col()
            .gap(px(layout::SPACE_XS))
            .p(px(layout::SPACE_MD))
            .bg(t.surface)
            .text_size(px(layout::chrome(layout::TEXT_SM)));
        let line = |text: String| div().text_color(t.text_muted).child(text);
        let title = |text: String| {
            div()
                .text_size(px(layout::chrome(layout::TEXT_MD)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.text)
                .child(text)
        };
        let profile_of = |id: &str| self.profiles.iter().find(|profile| profile.id == id);
        let described = |profile: &Profile| {
            let endpoint = profile.config.endpoint();
            match endpoint.is_empty() {
                true => profile.config.target().label(),
                false => format!("{} \u{b7} {endpoint}", profile.config.target().label()),
            }
        };
        let count = |n: usize, one: &str, many: &str| match n {
            1 => format!("1 {one}"),
            _ => format!("{n} {many}"),
        };
        let Some(node) = selected else {
            return pane
                .items_center()
                .justify_center()
                .child(line("Select a console".to_string()))
                .into_any_element();
        };
        let pane = pane.child(title(node.label.clone()));
        match &node.id {
            NodeId::Console { profile, tab } => {
                return self.render_console_output(profile, Some(*tab), cx);
            }
            NodeId::Connection(profile) => pane
                .children(profile_of(profile).map(|profile| line(described(profile))))
                .child(line(count(node.children.len(), "console", "consoles")))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(self.render_console_output(profile, None, cx)),
                ),
            NodeId::Group(_) | NodeId::Root => pane.child(line(count(
                connections_under(node),
                "connection",
                "connections",
            ))),
        }
        .into_any_element()
    }
}

/// How many connections `node` holds, at any depth.
fn connections_under(node: &model::Node) -> usize {
    match node.id {
        NodeId::Connection(_) => 1,
        _ => node.children.iter().map(connections_under).sum(),
    }
}
