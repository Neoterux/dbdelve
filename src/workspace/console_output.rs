//! A console's Output in the Services dock: what `crate::console_output`
//! keeps, written at the two points a run already records itself (sent and
//! landed), and drawn as a selectable log.

use gpui::{MouseButton, MouseDownEvent, SharedString};
use gpui_base::SelectableText;

use super::*;
use crate::{
    console_output::{self as output, Event},
    store::HistoryEntry,
};

impl Workspace {
    /// A recorded run on its way out of query tab `query`.
    pub(super) fn log_sent(&mut self, id: &str, generation: u64, query: u64, run: &HistoryEntry) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        let connection = profile.name.clone();
        if let Some(tab) = profile.session.query_tab_mut(query) {
            tab.output.push(
                run.at.unwrap_or_else(output::now),
                Event::Sent {
                    connection,
                    sql: run.sql.clone(),
                },
            );
        }
    }

    /// A recorded run landed on `tab`: what the server said while it ran,
    /// read off the state it landed in, then its outcome.
    pub(super) fn log_landed(
        &mut self,
        id: &str,
        generation: u64,
        tab: Tab,
        lane: Option<&session::Lane>,
        run: &HistoryEntry,
    ) {
        let Tab::Query(query) = tab else {
            return;
        };
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        let said = match profile.session.slot_at(tab, lane) {
            Some((QueryState::Complete { messages, .. }, _)) => messages.clone(),
            _ => Vec::new(),
        };
        if let Some(tab) = profile.session.query_tab_mut(query) {
            let now = output::now();
            for message in said {
                tab.output.push(now, Event::Message(message));
            }
            tab.output.push(now, Event::landed(run));
        }
    }

    fn clear_console_output(&mut self, profile: &str, query: u64, cx: &mut Context<Self>) {
        if let Some(tab) = self
            .profiles
            .iter_mut()
            .find(|found| found.id == profile)
            .and_then(|found| found.session.query_tab_mut(query))
        {
            tab.output.clear();
            cx.notify();
        }
    }

    /// The Output of the console `query` on `profile`, or with `query` `None`
    /// every console of that connection's, merged in the order things happened.
    pub(super) fn render_console_output(
        &self,
        profile: &str,
        query: Option<u64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = *theme(cx);
        let code = fonts(cx).editor.clone();
        let tabs: Vec<&session::QueryTab> = self
            .profiles
            .iter()
            .find(|found| found.id == profile)
            .map(|found| {
                found
                    .session
                    .queries
                    .iter()
                    .filter(|tab| query.is_none_or(|query| tab.id == query))
                    .collect()
            })
            .unwrap_or_default();
        let mut entries: Vec<&output::Entry> =
            tabs.iter().flat_map(|tab| tab.output.entries()).collect();
        // Stable, so one console's lines keep their order within a moment.
        entries.sort_by_key(|entry| entry.at);
        let empty = entries.is_empty();
        let followed = match tabs.as_slice() {
            [tab] => {
                if tab.output.follow() {
                    tab.output.scroll.scroll_to_bottom();
                }
                Some(tab.output.scroll.clone())
            }
            _ => None,
        };
        let lines = entries.into_iter().enumerate().map(|(order, entry)| {
            div()
                .text_color(match entry.event.is_error() {
                    true => t.danger,
                    false => t.text,
                })
                .child(
                    SelectableText::new(("output-line", order), output::line(entry))
                        .document_order(order as u64),
                )
        });
        let log = div()
            .id("services-output-log")
            .debug_selector(|| "services-output".into())
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .when_some(followed, |log, scroll| log.track_scroll(&scroll))
            .p(px(layout::SPACE_SM))
            .flex()
            .flex_col()
            .gap(px(2.))
            .font_family(code)
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            // Copy is `Root`'s, which reads the window's selection; a focused
            // buffer or grid would take the keystroke for a copy of its own.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workspace, _: &MouseDownEvent, window, cx| {
                    workspace.focus.focus(window, cx)
                }),
            )
            .when(empty, |log| {
                log.items_center()
                    .justify_center()
                    .font_family(fonts(cx).chrome.clone())
                    .text_color(t.text_muted)
                    .child("Nothing has run here yet")
            })
            .children(lines);
        let clear = query.map(|query| {
            let profile = profile.to_string();
            icon_button(
                SharedString::from("services-output-clear"),
                icon::DELETE,
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .debug_selector(|| "services-output-clear".into())
            .tooltip("Clear")
            .disabled(empty)
            .on_click(cx.listener(move |workspace, _, _, cx| {
                workspace.clear_console_output(&profile, query, cx)
            }))
        });
        div()
            .relative()
            .size_full()
            .min_h_0()
            .child(log)
            .children(clear.map(|clear| {
                div()
                    .absolute()
                    .top(px(layout::SPACE_XS))
                    .right(px(layout::SPACE_SM))
                    .child(clear)
            }))
            .into_any_element()
    }
}
