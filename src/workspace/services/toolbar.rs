//! The Services toolbar's own actions, as DataGrip's Services tool window
//! has them: a new console on the selected connection, the eye that lists
//! idle connections too, a jump to the selected console's tab, and expand
//! and collapse all. Each routes into what already exists: New Console is
//! New Query Here, the jump is a click on the chip.

use gpui_component::Selectable as _;

use super::*;

impl Workspace {
    /// The toolbar's buttons, after its title.
    pub(super) fn render_services_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *theme(cx);
        let root = self.services_tree();
        let selected = self
            .services
            .selected
            .as_ref()
            .filter(|id| root.find(id).is_some());
        let has_connection = selected.and_then(NodeId::profile).is_some();
        let show_idle = self.services.show_idle;
        let workspace = cx.entity().downgrade();
        let act = move |action: fn(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            let workspace = workspace.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                _ = workspace.update(cx, |workspace, cx| action(workspace, window, cx));
            }
        };
        let button = |id: &'static str, glyph: &'static str| {
            icon_button(id, glyph, Tone::Quiet, Control::Inline, t)
                .debug_selector(move || id.to_string())
        };
        div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .ml(px(layout::SPACE_SM))
            .child(
                button("services-new-console", icon::PLUS)
                    .tooltip("New console on the selected connection")
                    .disabled(!has_connection)
                    .on_click(act(Workspace::services_new_console)),
            )
            .child(
                button(
                    "services-show-idle",
                    match show_idle {
                        true => icon::SHOW_IDLE,
                        false => icon::HIDE_IDLE,
                    },
                )
                .selected(show_idle)
                .tooltip(match show_idle {
                    true => "Hide idle connections",
                    false => "Show idle connections",
                })
                .on_click(act(Workspace::services_toggle_idle)),
            )
            .child(
                button("services-jump", icon::JUMP_TO_TAB)
                    .tooltip("Jump to the tab")
                    .disabled(!has_connection)
                    .on_click(act(Workspace::services_jump)),
            )
            .child(
                button("services-expand-all", icon::EXPAND_ALL)
                    .tooltip("Expand all")
                    .on_click(act(Workspace::services_expand_all)),
            )
            .child(
                button("services-collapse-all", icon::COLLAPSE_ALL)
                    .tooltip("Collapse all")
                    .on_click(act(Workspace::services_collapse_all)),
            )
            .into_any_element()
    }

    /// The selection when it is still in the tree: a console closed or a
    /// connection dropped since leaves nothing selected for the toolbar.
    fn services_selection(&self) -> Option<NodeId> {
        let selected = self.services.selected.clone()?;
        self.services_tree().find(&selected).map(|_| selected)
    }

    /// New Console: New Query Here on the selected connection, or on the
    /// selected console's; the new tab is selected, and every row above it
    /// opened so it shows.
    fn services_new_console(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self
            .services_selection()
            .and_then(|id| id.profile().map(str::to_string))
        else {
            return;
        };
        let Some(index) = self.profile_index(&profile) else {
            return;
        };
        let tab = self.profiles[index].session.next_query_id;
        self.new_query_here(&profile, None, None, window, cx);
        let opened = self.profiles.get(index).is_some_and(|found| {
            found.id == profile && found.session.queries.iter().any(|query| query.id == tab)
        });
        if opened {
            let console = NodeId::Console { profile, tab };
            for ancestor in self.services_tree().ancestors(&console).unwrap_or_default() {
                self.services.collapsed.remove(&ancestor);
            }
            self.services.selected = Some(console);
        }
        cx.notify();
    }

    fn services_toggle_idle(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.services.show_idle = !self.services.show_idle;
        cx.notify();
    }

    /// Jump: a console's tab to the front, as a click on its row; a
    /// connection's tab in front of it, as a click on that chip.
    fn services_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.services_selection() {
            Some(console @ NodeId::Console { .. }) => self.click_service(console, window, cx),
            Some(NodeId::Connection(profile)) => {
                if let Some(index) = self.profile_index(&profile) {
                    let tab = self.profiles[index].session.active;
                    self.activate_chip(index, tab, window, cx);
                }
                cx.notify();
            }
            Some(NodeId::Root | NodeId::Group(_)) | None => {}
        }
    }

    fn services_expand_all(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.services.collapsed.clear();
        cx.notify();
    }

    fn services_collapse_all(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.services.collapsed = model::foldable(&self.services_tree());
        cx.notify();
    }
}
