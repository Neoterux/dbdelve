//! The Services dock's Tx control: the auto-commit switch, Commit and Roll
//! Back for the selected console or connection, and the marker on a row
//! whose session holds a transaction open.
//!
//! Nothing here sends anything of its own. Each control brings the selected
//! console (or the connection) to the front and runs the action the tab's own
//! bar and the palette run (`workspace/transactions.rs`), so its `BEGIN`,
//! `COMMIT` or `ROLLBACK` is still appended to the buffer and run from there,
//! as `AGENTS.md` hard rule 1 requires.

use gpui::SharedString;
use gpui_component::tooltip::Tooltip;

use super::*;
use crate::{
    icons::icon,
    services::{self as model, TxControl},
    ui::{control as button_control, quiet_ink},
};

/// One of the dock's transaction controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxAct {
    /// A chip of the auto-commit switch: `true` for Auto.
    AutoCommit(bool),
    Commit,
    RollBack,
}

impl Workspace {
    /// What the Tx control can do for the selected row now.
    pub(crate) fn services_tx_control(&self) -> TxControl {
        model::tx_control(&self.services_listed(), self.services.selected.as_ref())
    }

    /// Run `act` on the selected row's connection, from the selected console
    /// when one is selected. Read again here rather than trusted from the
    /// frame that drew the control: a run since may have changed it.
    pub(crate) fn services_tx(&mut self, act: TxAct, window: &mut Window, cx: &mut Context<Self>) {
        let control = self.services_tx_control();
        let allowed = match act {
            TxAct::AutoCommit(_) => control.can_toggle(),
            TxAct::Commit => control.can_commit(),
            TxAct::RollBack => control.can_roll_back(),
        };
        let TxControl::Ready {
            profile,
            console,
            tx,
        } = control
        else {
            return;
        };
        // One action that flips, two chips that name a side: the lit one
        // does nothing, as on the tab's own bar.
        if !allowed || act == TxAct::AutoCommit(tx.auto_commit) {
            return;
        }
        let Some(index) = self.profiles.iter().position(|found| found.id == profile) else {
            return;
        };
        match console {
            Some(tab) => self.activate_chip(index, Tab::Query(tab), window, cx),
            None if self.active != Some(index) => self.activate(index, cx),
            None => {}
        }
        if self.active != Some(index) {
            return;
        }
        match act {
            TxAct::AutoCommit(_) => self.toggle_auto_commit(&ToggleAutoCommit, window, cx),
            TxAct::Commit => self.commit_transaction(&CommitTransaction, window, cx),
            TxAct::RollBack => self.rollback_transaction(&RollbackTransaction, window, cx),
        }
    }

    /// The Tx group at the end of the dock's toolbar: `Tx`, Auto and Manual,
    /// then Commit and Roll Back, each live only where its action would act,
    /// and the whole group saying why when there is nothing to drive.
    pub(crate) fn render_services_tx(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *theme(cx);
        let control = self.services_tx_control();
        let tx = control.tx();
        let chip = |choice: bool, label: &'static str, cx: &mut Context<Self>| {
            let live = control.can_toggle();
            let lit = tx.is_some_and(|tx| tx.auto_commit == choice);
            div()
                .id(SharedString::from(format!("services-tx-chip-{label}")))
                .debug_selector(move || format!("services-tx-{}", label.to_lowercase()))
                .flex()
                .items_center()
                .h(px(layout::chrome(layout::TAB_CHIP_HEIGHT)))
                .px(px(layout::SPACE_SM))
                .rounded(px(layout::RADIUS_CONTROL))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .whitespace_nowrap()
                .map(|chip| match (live, lit) {
                    (true, true) => chip.bg(t.element_active).text_color(t.text),
                    (true, false) => chip
                        .text_color(t.text_muted)
                        .hover(|style| style.bg(t.element_hover)),
                    (false, _) => chip.text_color(t.text_faint),
                })
                .child(label)
                .when(live, |chip| {
                    chip.on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
                        workspace.services_tx(TxAct::AutoCommit(choice), window, cx);
                    }))
                })
        };
        let end = |act: TxAct,
                   path: &'static str,
                   live: bool,
                   tip: &'static str,
                   cx: &mut Context<Self>| {
            let size = Control::Compact;
            let name = match act {
                TxAct::Commit => "services-tx-commit",
                _ => "services-tx-rollback",
            };
            let button = button_control(name, Tone::Quiet, size)
                .w(px(size.height()))
                .p_0()
                .child(
                    icon(path)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(quiet_ink(t, live)),
                )
                .disabled(!live)
                .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
                    workspace.services_tx(act, window, cx);
                }));
            let button = match act {
                TxAct::Commit => button.tooltip_with_action(tip, &CommitTransaction, None),
                _ => button.tooltip_with_action(tip, &RollbackTransaction, None),
            };
            div().debug_selector(move || name.into()).child(button)
        };
        let reason = control.reason().map(str::to_string);
        let auto = chip(true, "Auto", cx);
        let manual = chip(false, "Manual", cx);
        let commit = end(
            TxAct::Commit,
            icon::CHECK,
            control.can_commit(),
            "Commit",
            cx,
        );
        let rollback = end(
            TxAct::RollBack,
            icon::RESET,
            control.can_roll_back(),
            "Roll Back",
            cx,
        );
        div()
            .id("services-tx")
            .debug_selector(|| "services-tx".into())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_faint)
                    .child("Tx"),
            )
            .child(auto)
            .child(manual)
            .child(commit)
            .child(rollback)
            .when_some(reason, |group, reason| {
                let reason = SharedString::from(reason);
                group.tooltip(move |window, cx| Tooltip::new(reason.clone()).build(window, cx))
            })
            .into_any_element()
    }
}

/// The marker on a row whose session holds a transaction open: `Tx` on the
/// amber wash an unapplied edit wears, since both are work not yet made
/// permanent.
pub(crate) fn tx_marker(t: Theme, name: String) -> AnyElement {
    div()
        .debug_selector(move || name)
        .flex_none()
        .px(px(layout::SPACE_XS))
        .rounded(px(layout::RADIUS_CONTROL))
        .bg(t.edited)
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text)
        .child("Tx")
        .into_any_element()
}
