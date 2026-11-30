//! Auto-refresh: a tab re-running itself on a timer, as DataGrip's result
//! refresh does. Off by default, per tab, for the session only.
//!
//! A refresh only ever reads. A table or collection tab re-fetches its rows,
//! as Refresh does; a query tab re-runs the statement behind its rows, and only
//! when that statement is a plain read: one that writes would write again on
//! every tick, so the timer pauses instead and says why.

use std::time::Duration;

use super::*;
use crate::{
    actions::{SetAutoRefresh, ToggleAutoRefreshPause},
    session::AutoRefresh,
};

/// The intervals the menu offers, in seconds.
pub(crate) const AUTO_REFRESH_SECONDS: [u64; 5] = [5, 10, 30, 60, 300];

/// What a tick did, and whether the timer should keep going.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Tick {
    Refreshed,
    /// Not now (off screen, busy, unsaved edits, paused); try next time.
    Skipped,
    /// The tab or its connection is gone: the timer stops.
    Gone,
}

impl Workspace {
    pub(crate) fn set_auto_refresh(
        &mut self,
        action: &SetAutoRefresh,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let seconds = action.seconds;
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let tab = profile.session.active;
        match seconds.filter(|seconds| *seconds > 0) {
            None => {
                profile.session.auto_refresh.remove(&tab);
            }
            Some(seconds) => {
                let every = Duration::from_secs(seconds);
                let timer = Self::auto_refresh_timer(profile.id.clone(), tab, every, cx);
                profile.session.auto_refresh.insert(
                    tab,
                    AutoRefresh {
                        every,
                        paused: false,
                        _timer: timer,
                    },
                );
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_auto_refresh_pause(
        &mut self,
        _: &ToggleAutoRefreshPause,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let tab = profile.session.active;
        if let Some(refresh) = profile.session.auto_refresh.get_mut(&tab) {
            refresh.paused = !refresh.paused;
            cx.notify();
        }
    }

    /// The tab in front's interval and whether it is paused, for the toolbar.
    pub(crate) fn auto_refresh_state(session: &Session) -> Option<(Duration, bool)> {
        session
            .auto_refresh
            .get(&session.active)
            .map(|refresh| (refresh.every, refresh.paused))
    }

    fn auto_refresh_timer(
        profile: String,
        tab: Tab,
        every: Duration,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        cx.spawn(async move |workspace, cx| {
            loop {
                cx.background_executor().timer(every).await;
                let ticked = workspace.update(cx, |workspace, cx| {
                    workspace.auto_refresh_tick(&profile, tab, cx)
                });
                if !matches!(ticked, Ok(Tick::Refreshed | Tick::Skipped)) {
                    break;
                }
            }
        })
    }

    /// One tick of `tab`'s timer on `profile_id`.
    pub(crate) fn auto_refresh_tick(
        &mut self,
        profile_id: &str,
        tab: Tab,
        cx: &mut Context<Self>,
    ) -> Tick {
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)
        else {
            return Tick::Gone;
        };
        let session = &profile.session;
        let exists = match tab {
            Tab::Query(id) => session.query_tab(id).is_some(),
            Tab::Object(id) => session.objects.iter().any(|object| object.id == id),
        };
        if !exists {
            if let Some(profile) = self
                .profiles
                .iter_mut()
                .find(|profile| profile.id == profile_id)
            {
                profile.session.auto_refresh.remove(&tab);
            }
            return Tick::Gone;
        }
        let Some(refresh) = session.auto_refresh.get(&tab) else {
            return Tick::Gone;
        };
        // Only the tab on screen refreshes: rows nobody is looking at need not
        // be fetched, and every refresh path acts on the connection in front.
        let in_front =
            self.profile().is_some_and(|front| front.id == profile_id) && session.active == tab;
        let connected = matches!(profile.state, ProfileState::Connected(_));
        // A refresh replaces the grid's rows, and with them any edit not yet
        // applied; a review or form open over the tab is mid-way through one.
        let editing = session
            .results(tab)
            .is_some_and(|results| results.read(cx).delegate().has_pending())
            || session.apply_review.is_some()
            || session.insert_form.is_some();
        if refresh.paused || !in_front || !connected || editing || session.running(tab) {
            return Tick::Skipped;
        }

        match tab {
            Tab::Object(id) => {
                let relation = session
                    .objects
                    .iter()
                    .find(|object| object.id == id)
                    .is_some_and(|object| matches!(object.body, ObjectBody::Relation { .. }));
                if !relation {
                    return Tick::Skipped;
                }
                self.refresh_relation(id, cx);
                Tick::Refreshed
            }
            Tab::Query(id) => {
                let engine = profile.config.engine();
                let Some(query) = session.query_tab(id) else {
                    return Tick::Gone;
                };
                if query
                    .queue
                    .as_ref()
                    .is_some_and(|queue| queue.done.len() > 1)
                {
                    self.pause_auto_refresh(
                        tab,
                        "Auto-refresh paused: it re-runs one statement, and this tab's last run \
                         had several.",
                        cx,
                    );
                    return Tick::Skipped;
                }
                // Nothing has run on the tab yet: there is nothing to refresh.
                let Some(sql) = query.last_query.clone() else {
                    return Tick::Skipped;
                };
                if !crate::sql::rerunnable(engine, &sql) {
                    self.pause_auto_refresh(
                        tab,
                        "Auto-refresh paused: the statement behind these rows writes, and \
                         refreshing would run it again.",
                        cx,
                    );
                    return Tick::Skipped;
                }
                // Keeping the rows on screen until the new ones land, as a
                // table's refresh does: a tick that blanks the grid for a
                // spinner every few seconds is not a refresh to read through.
                self.execute_and_then(sql, tab, None, true, None, cx);
                Tick::Refreshed
            }
        }
    }

    fn pause_auto_refresh(&mut self, tab: Tab, why: &str, cx: &mut Context<Self>) {
        if let Some(refresh) = self
            .profile_mut()
            .and_then(|profile| profile.session.auto_refresh.get_mut(&tab))
        {
            refresh.paused = true;
        }
        self.note(why.to_string(), cx);
        cx.notify();
    }
}

/// How an interval reads on the toolbar and in the menu.
pub(crate) fn interval_label(every: Duration) -> String {
    match every.as_secs() {
        seconds if seconds >= 60 && seconds % 60 == 0 => format!("{} min", seconds / 60),
        seconds => format!("{seconds} s"),
    }
}
