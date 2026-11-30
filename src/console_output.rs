//! A console's Output, as the Services dock shows it: a line per thing its
//! query tab ran, newest last, read like DataGrip's log of a console.
//!
//! Built from what a run already records on its way out and as it lands
//! (`store::HistoryEntry`) and from what the server said while it ran, so
//! nothing here decides what runs. Held in memory for the tab's life only:
//! the history is what survives a quit, and this is a view of the session.

use std::{cell::Cell, collections::VecDeque};

use gpui::ScrollHandle;

use crate::store::HistoryEntry;

/// How many lines a console keeps. A run is two lines and a message one, so
/// this is a long afternoon's work, and the oldest go first.
pub(crate) const CAPACITY: usize = 500;

/// One line of the log: when it happened and what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// Milliseconds since the epoch.
    pub(crate) at: u64,
    /// The local zone's offset from UTC at `at`, in seconds, read when the
    /// line was written so formatting it reads no clock.
    pub(crate) offset: i64,
    pub(crate) event: Event,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A statement sent, on the connection named.
    Sent {
        connection: String,
        sql: String,
    },
    /// A statement that returned columns, and how many rows came back.
    Rows {
        rows: u64,
        capped: bool,
        ms: u64,
    },
    /// A statement with no columns, and the server's count.
    Affected {
        rows: u64,
        ms: u64,
    },
    /// A statement that said neither.
    Done {
        ms: u64,
    },
    Cancelled {
        ms: u64,
    },
    Failed {
        message: String,
    },
    /// Something the server said while the statement ran (a notice, a
    /// `PRINT`), as it said it.
    Message(String),
}

impl Event {
    pub(crate) fn is_error(&self) -> bool {
        matches!(self, Event::Failed { .. })
    }

    /// A run's outcome as its history line records it.
    pub(crate) fn landed(run: &HistoryEntry) -> Self {
        let ms = run.ms.unwrap_or_default();
        if let Some(message) = &run.error {
            return Event::Failed {
                message: message.clone(),
            };
        }
        if run.cancelled {
            return Event::Cancelled { ms };
        }
        match (run.rows, run.affected) {
            (Some(rows), _) => Event::Rows {
                rows,
                capped: run.capped,
                ms,
            },
            (None, Some(rows)) => Event::Affected { rows, ms },
            (None, None) => Event::Done { ms },
        }
    }
}

/// A console's lines, bounded at [`CAPACITY`], and where its pane is
/// scrolled to.
#[derive(Default)]
pub(crate) struct Log {
    entries: VecDeque<Entry>,
    /// How many lines were ever written, so the pane can tell a new one from
    /// the oldest falling off when the log is full.
    written: u64,
    /// `written` as of the last frame the pane followed to the bottom.
    followed: Cell<u64>,
    pub(crate) scroll: ScrollHandle,
}

impl Log {
    pub(crate) fn push(&mut self, at: u64, event: Event) {
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            at,
            offset: local_offset(at),
            event,
        });
        self.written += 1;
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(crate) fn entries(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.entries.iter()
    }

    /// Whether a line was written since the pane last went to the bottom,
    /// marking it followed: newest at the bottom means the pane goes there
    /// when something lands, and only then, so it can still be scrolled up.
    pub(crate) fn follow(&self) -> bool {
        self.followed.replace(self.written) != self.written
    }
}

/// The line `entry` reads as.
pub(crate) fn line(entry: &Entry) -> String {
    let said = match &entry.event {
        Event::Sent { connection, sql } => format!("{connection}> {}", sql.trim()),
        Event::Rows { rows, capped, ms } => format!(
            "{} retrieved in {}{}",
            count(*rows, "row", "rows"),
            took(*ms),
            match capped {
                true => " (stopped at the row limit)",
                false => "",
            }
        ),
        Event::Affected { rows, ms } => {
            format!("{} affected in {}", count(*rows, "row", "rows"), took(*ms))
        }
        Event::Done { ms } => format!("Completed in {}", took(*ms)),
        Event::Cancelled { ms } => format!("Cancelled after {}", took(*ms)),
        Event::Failed { message } => message.trim_end().to_string(),
        Event::Message(message) => message.trim_end().to_string(),
    };
    format!("[{}] {said}", clock(entry.at, entry.offset))
}

/// `at` on a 24-hour clock in the zone `offset` seconds from UTC.
fn clock(at: u64, offset: i64) -> String {
    let seconds = (at / 1_000) as i64 + offset;
    let of_day = seconds.rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
}

fn count(n: u64, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        _ => format!("{n} {many}"),
    }
}

fn took(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms} ms"),
        _ => format!("{:.1} s", ms as f64 / 1_000.),
    }
}

/// Now, in milliseconds since the epoch.
pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The local zone's offset at `at`. `time` is built here without its
/// `local-offset` feature, so it is asked of the C library.
#[cfg(unix)]
fn local_offset(at: u64) -> i64 {
    let seconds = (at / 1_000) as libc::time_t;
    // SAFETY: `localtime_r` writes only into the `tm` it is handed, which
    // lives for the call, and reads only `seconds`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    match unsafe { libc::localtime_r(&seconds, &mut tm) }.is_null() {
        true => 0,
        false => tm.tm_gmtoff as i64,
    }
}

/// ponytail: UTC off Unix. Windows' `GetTimeZoneInformation` (or `time`'s
/// `local-offset`) is the upgrade if a Windows user notices the clock.
#[cfg(not(unix))]
fn local_offset(_: u64) -> i64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 13:02:11 UTC.
    const AT: u64 = 1_699_966_931_000;

    fn at(event: Event) -> Entry {
        Entry {
            at: AT,
            offset: 0,
            event,
        }
    }

    #[test]
    fn each_event_reads_as_its_line() {
        let sent = Event::Sent {
            connection: "Production".into(),
            sql: "SELECT * FROM foo;\n".into(),
        };
        assert_eq!(line(&at(sent)), "[13:02:11] Production> SELECT * FROM foo;");
        let rows = Event::Rows {
            rows: 120,
            capped: false,
            ms: 84,
        };
        assert_eq!(line(&at(rows)), "[13:02:11] 120 rows retrieved in 84 ms");
        let capped = Event::Rows {
            rows: 1,
            capped: true,
            ms: 1_300,
        };
        assert_eq!(
            line(&at(capped)),
            "[13:02:11] 1 row retrieved in 1.3 s (stopped at the row limit)"
        );
        assert_eq!(
            line(&at(Event::Affected { rows: 3, ms: 5 })),
            "[13:02:11] 3 rows affected in 5 ms"
        );
        assert_eq!(
            line(&at(Event::Done { ms: 2 })),
            "[13:02:11] Completed in 2 ms"
        );
        assert_eq!(
            line(&at(Event::Cancelled { ms: 900 })),
            "[13:02:11] Cancelled after 900 ms"
        );
        let failed = Event::Failed {
            message: "relation \"bar\" does not exist\n".into(),
        };
        assert_eq!(
            line(&at(failed)),
            "[13:02:11] relation \"bar\" does not exist"
        );
        let notice = Event::Message("NOTICE:  relation \"x\" already exists, skipping".into());
        assert_eq!(
            line(&at(notice)),
            "[13:02:11] NOTICE:  relation \"x\" already exists, skipping"
        );
    }

    #[test]
    fn the_clock_is_read_in_the_offset_given() {
        assert_eq!(clock(AT, 0), "13:02:11");
        assert_eq!(clock(AT, -5 * 3_600), "08:02:11");
        assert_eq!(clock(AT, 12 * 3_600), "01:02:11");
    }

    #[test]
    fn an_outcome_reads_off_its_history_line() {
        let run = HistoryEntry {
            sql: "select 1".into(),
            ms: Some(7),
            rows: Some(1),
            capped: true,
            ..HistoryEntry::default()
        };
        assert_eq!(
            Event::landed(&run),
            Event::Rows {
                rows: 1,
                capped: true,
                ms: 7
            }
        );
        let affected = HistoryEntry {
            rows: None,
            affected: Some(4),
            ..run.clone()
        };
        assert_eq!(Event::landed(&affected), Event::Affected { rows: 4, ms: 7 });
        let cancelled = HistoryEntry {
            cancelled: true,
            ..run.clone()
        };
        assert_eq!(Event::landed(&cancelled), Event::Cancelled { ms: 7 });
        let failed = HistoryEntry {
            error: Some("boom".into()),
            ..run
        };
        assert!(Event::landed(&failed).is_error());
    }

    #[test]
    fn the_log_keeps_its_newest_lines_and_follows_each_new_one() {
        let mut log = Log::default();
        assert!(!log.follow());
        for ms in 0..CAPACITY as u64 + 2 {
            log.push(AT, Event::Done { ms });
        }
        assert_eq!(log.entries().count(), CAPACITY);
        assert_eq!(
            log.entries().next().map(|entry| &entry.event),
            Some(&Event::Done { ms: 2 })
        );
        assert!(log.follow());
        assert!(!log.follow(), "followed once per line written");
        log.clear();
        assert_eq!(log.entries().count(), 0);
    }
}
