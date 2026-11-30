//! The Services dock's tree: every connected connection under its project,
//! and its consoles (the open query tabs) under it. A pure function of what
//! the workspace holds, rebuilt every frame the dock is drawn: a handful of
//! connections and their tabs costs nothing to walk, and nothing kept between
//! frames can go stale when a tab closes or a connection drops.
//!
//! `workspace/services.rs` reads the profiles into [`Listed`] and draws the
//! rows; nothing here knows about gpui.

use std::collections::HashSet;

use crate::{store::StoredProject, theme::ConnectionColor};

/// The root's label: what DataGrip calls the group its data sources hang from.
pub(crate) const ROOT_LABEL: &str = "Database";
/// The group of connections in no project, as the sidebar words it.
pub(crate) const NO_PROJECT: &str = "No project";

/// One connection as the tree is told about it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Listed {
    pub(crate) id: String,
    pub(crate) name: String,
    /// What the detail pane names it by: the target's label.
    pub(crate) engine: String,
    pub(crate) color: Option<ConnectionColor>,
    /// Whether it has a live session. Only those are listed, unless the dock
    /// shows idle connections too.
    pub(crate) connected: bool,
    /// Its open query tabs, in strip order.
    pub(crate) consoles: Vec<Console>,
    /// Its own session's transaction, as the Tx control reads it.
    pub(crate) tx: Tx,
    /// Whether a transaction of the user's is open on any of its sessions,
    /// its own or one bound to another database
    /// (`Profile::any_transaction_open`): what its row is marked by.
    pub(crate) in_transaction: bool,
}

/// An open query tab, by its id and the name its chip shows.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Console {
    pub(crate) tab: u64,
    pub(crate) title: String,
    /// The database it is bound to, whose session auto-commits and is no
    /// transaction of the connection's (`QueryTab::binding`).
    pub(crate) bound: Option<String>,
    /// Whether a transaction is open on the session it runs on
    /// (`Profile::transaction_open_for`): every unbound console of a
    /// connection shares its session, so they are all marked together.
    pub(crate) in_transaction: bool,
}

/// A connection's own transaction state: what `views::render_transaction`
/// reads off the profile in front, read off every profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tx {
    /// Whether the engine has a transaction for the user to drive
    /// (`Engine::begins_transaction`).
    pub(crate) supported: bool,
    pub(crate) auto_commit: bool,
    /// Whether a transaction is open on its own session.
    pub(crate) open: bool,
    /// Whether that transaction failed and can only be rolled back.
    pub(crate) failed: bool,
}

/// What the dock's Tx control can do for the selected row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TxControl {
    /// Nothing selected, or a group or the root: drawn, and dead.
    Idle,
    /// A connection or console with no transaction to drive, and why.
    Unavailable(String),
    /// The connection's own transaction, driven from `console` when a
    /// console is selected and from whichever tab is in front otherwise.
    Ready {
        profile: String,
        console: Option<u64>,
        tx: Tx,
    },
}

impl TxControl {
    pub(crate) fn tx(&self) -> Option<Tx> {
        match self {
            Self::Ready { tx, .. } => Some(*tx),
            _ => None,
        }
    }

    /// Whether Toggle Auto-commit has something to switch.
    pub(crate) fn can_toggle(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    /// Whether Commit would be sent: a transaction is open and has not
    /// failed, since a failed one's `COMMIT` rolls it back.
    pub(crate) fn can_commit(&self) -> bool {
        self.tx().is_some_and(|tx| tx.open && !tx.failed)
    }

    /// Whether Roll Back would be sent: a transaction is open.
    pub(crate) fn can_roll_back(&self) -> bool {
        self.tx().is_some_and(|tx| tx.open)
    }

    /// Why the control is dead, for its tooltip.
    pub(crate) fn reason(&self) -> Option<&str> {
        match self {
            Self::Idle => Some("Select a connection or a console"),
            Self::Unavailable(why) => Some(why),
            Self::Ready { .. } => None,
        }
    }
}

/// The Tx control for `selected`, read off what the tree is told. A bound
/// console runs on a session of its database's, which auto-commits, so the
/// connection's transaction is not what it would drive.
pub(crate) fn tx_control(listed: &[Listed], selected: Option<&NodeId>) -> TxControl {
    let (profile, console) = match selected {
        Some(NodeId::Connection(profile)) => (profile, None),
        Some(NodeId::Console { profile, tab }) => (profile, Some(*tab)),
        Some(NodeId::Root | NodeId::Group(_)) | None => return TxControl::Idle,
    };
    let Some(connection) = listed
        .iter()
        .find(|connection| connection.id == *profile && connection.connected)
    else {
        return TxControl::Idle;
    };
    if !connection.tx.supported {
        return TxControl::Unavailable(format!(
            "{} has no transaction to hold open",
            connection.engine
        ));
    }
    if let Some(tab) = console {
        let Some(found) = connection.consoles.iter().find(|found| found.tab == tab) else {
            return TxControl::Idle;
        };
        if let Some(database) = &found.bound {
            return TxControl::Unavailable(format!(
                "Bound to {database}: its session auto-commits"
            ));
        }
    }
    TxControl::Ready {
        profile: profile.clone(),
        console,
        tx: connection.tx,
    }
}

/// What a node stands for. The dock's selection is one of these, and the
/// detail pane draws whichever it is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NodeId {
    Root,
    /// A project by name, or `None` for No project.
    Group(Option<String>),
    /// A connection by its profile's id.
    Connection(String),
    /// A query tab of a connection. Tab ids count from zero per profile, so
    /// the profile is part of the name.
    Console {
        profile: String,
        tab: u64,
    },
}

impl NodeId {
    /// The connection a node belongs to: itself, or a console's. What New
    /// Console opens its tab on.
    pub(crate) fn profile(&self) -> Option<&str> {
        match self {
            NodeId::Connection(profile) | NodeId::Console { profile, .. } => Some(profile),
            NodeId::Root | NodeId::Group(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Node {
    pub(crate) id: NodeId,
    pub(crate) label: String,
    /// The connection's colour, on its own row and its consoles'.
    pub(crate) color: Option<ConnectionColor>,
    /// A connection with no live session, listed for its open tabs, and
    /// those tabs: drawn dimmed.
    pub(crate) idle: bool,
    /// Whether a transaction is open where it runs: its row is marked.
    pub(crate) in_transaction: bool,
    pub(crate) children: Vec<Node>,
}

impl Node {
    /// The node `id` names, at any depth.
    pub(crate) fn find(&self, id: &NodeId) -> Option<&Node> {
        if self.id == *id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(id))
    }

    /// The nodes from the root down to `id`'s parent, or `None` when `id` is
    /// not in the tree.
    pub(crate) fn ancestors(&self, id: &NodeId) -> Option<Vec<NodeId>> {
        if self.id == *id {
            return Some(Vec::new());
        }
        self.children.iter().find_map(|child| {
            let mut path = child.ancestors(id)?;
            path.insert(0, self.id.clone());
            Some(path)
        })
    }
}

/// The whole tree: the root, then the groups as the sidebar draws them (No
/// project first, and only while a project exists; with none, the
/// connections hang from the root itself), then each connected connection in
/// the order the profiles are kept, then its consoles. A group with nothing
/// connected in it is left out: the dock lists what is running, not what is
/// configured. With `show_idle`, a connection that is not connected but has
/// tabs open is listed too, marked idle, as DataGrip's eye toggle lists them.
pub(crate) fn tree(projects: &[StoredProject], listed: &[Listed], show_idle: bool) -> Node {
    // One bucket per project and the first for the connections in none. A
    // connection a second project also names stays under the first, as it
    // does in the sidebar.
    let mut buckets: Vec<Vec<Node>> = vec![Vec::new(); projects.len() + 1];
    let shown = |connection: &&Listed| {
        connection.connected || (show_idle && !connection.consoles.is_empty())
    };
    for connection in listed.iter().filter(shown) {
        let bucket = projects
            .iter()
            .position(|project| project.connections.contains(&connection.id))
            .map_or(0, |at| at + 1);
        buckets[bucket].push(connection_node(connection));
    }
    let children = if projects.is_empty() {
        buckets.swap_remove(0)
    } else {
        let groups = std::iter::once((None, NO_PROJECT.to_string()))
            .chain(
                projects
                    .iter()
                    .map(|project| (Some(project.name.clone()), project.name.clone())),
            )
            .zip(buckets);
        groups
            .filter(|(_, members)| !members.is_empty())
            .map(|((name, label), members)| Node {
                id: NodeId::Group(name),
                label,
                color: None,
                idle: false,
                in_transaction: false,
                children: members,
            })
            .collect()
    };
    Node {
        id: NodeId::Root,
        label: ROOT_LABEL.to_string(),
        color: None,
        idle: false,
        in_transaction: false,
        children,
    }
}

fn connection_node(connection: &Listed) -> Node {
    let idle = !connection.connected;
    Node {
        id: NodeId::Connection(connection.id.clone()),
        label: connection.name.clone(),
        color: connection.color,
        idle,
        in_transaction: connection.in_transaction,
        children: connection
            .consoles
            .iter()
            .map(|console| Node {
                id: NodeId::Console {
                    profile: connection.id.clone(),
                    tab: console.tab,
                },
                label: console.title.clone(),
                color: connection.color,
                idle,
                in_transaction: console.in_transaction,
                children: Vec::new(),
            })
            .collect(),
    }
}

/// One drawn row of the tree.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub(crate) id: NodeId,
    pub(crate) label: String,
    pub(crate) depth: usize,
    pub(crate) color: Option<ConnectionColor>,
    pub(crate) idle: bool,
    /// `None` for a row with nothing under it, which draws no chevron.
    pub(crate) expanded: Option<bool>,
    pub(crate) in_transaction: bool,
}

/// The rows to draw, top to bottom: every node whose ancestors are all open.
/// A node is open unless `collapsed` names it, so a connection that comes
/// up shows its consoles at once.
pub(crate) fn rows(root: &Node, collapsed: &HashSet<NodeId>) -> Vec<Row> {
    let mut rows = Vec::new();
    push_rows(root, 0, collapsed, &mut rows);
    rows
}

fn push_rows(node: &Node, depth: usize, collapsed: &HashSet<NodeId>, rows: &mut Vec<Row>) {
    let open = !collapsed.contains(&node.id);
    rows.push(Row {
        id: node.id.clone(),
        label: node.label.clone(),
        depth,
        color: node.color,
        idle: node.idle,
        expanded: (!node.children.is_empty()).then_some(open),
        in_transaction: node.in_transaction,
    });
    if open {
        for child in &node.children {
            push_rows(child, depth + 1, collapsed, rows);
        }
    }
}

/// Every node Collapse All folds: each one with something under it but the
/// root, so the dock comes down to its groups (or, with no project, its
/// connections) rather than to a single row.
pub(crate) fn foldable(root: &Node) -> HashSet<NodeId> {
    let mut folded = HashSet::new();
    for child in &root.children {
        push_foldable(child, &mut folded);
    }
    folded
}

fn push_foldable(node: &Node, folded: &mut HashSet<NodeId>) {
    if node.children.is_empty() {
        return;
    }
    folded.insert(node.id.clone());
    for child in &node.children {
        push_foldable(child, folded);
    }
}

/// What an unsaved query tab is called, by where it stands among the unsaved
/// ones: the strip's chip and the dock's console say the same.
pub(crate) fn unsaved_label(position: usize) -> String {
    match position {
        0 => "New Query".to_string(),
        _ => format!("New Query {}", position + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(id: &str, connected: bool, consoles: &[(u64, &str)]) -> Listed {
        Listed {
            id: id.to_string(),
            name: id.to_uppercase(),
            engine: "PostgreSQL".to_string(),
            color: None,
            connected,
            consoles: consoles
                .iter()
                .map(|(tab, title)| Console {
                    tab: *tab,
                    title: title.to_string(),
                    bound: None,
                    in_transaction: false,
                })
                .collect(),
            tx: Tx {
                supported: true,
                auto_commit: true,
                ..Tx::default()
            },
            in_transaction: false,
        }
    }

    fn project(name: &str, members: &[&str]) -> StoredProject {
        StoredProject {
            name: name.to_string(),
            connections: members.iter().map(|id| id.to_string()).collect(),
            ..StoredProject::default()
        }
    }

    fn labels(rows: &[Row]) -> Vec<(usize, &str)> {
        rows.iter()
            .map(|row| (row.depth, row.label.as_str()))
            .collect()
    }

    #[test]
    fn connections_hang_from_the_root_while_there_is_no_project() {
        let root = tree(&[], &[listed("a", true, &[(0, "New Query")])], false);
        assert_eq!(
            labels(&rows(&root, &HashSet::new())),
            [(0, ROOT_LABEL), (1, "A"), (2, "New Query")]
        );
    }

    #[test]
    fn only_connected_connections_are_listed() {
        let root = tree(
            &[],
            &[
                listed("idle", false, &[(0, "New Query")]),
                listed("live", true, &[]),
            ],
            false,
        );
        assert_eq!(
            labels(&rows(&root, &HashSet::new())),
            [(0, ROOT_LABEL), (1, "LIVE")]
        );
    }

    #[test]
    fn groups_follow_the_sidebar_and_drop_those_with_nothing_connected() {
        let projects = [
            project("Shop", &["b", "c"]),
            project("Idle", &["d"]),
            project("Ops", &["e"]),
            // A second project naming `c` does not move it.
            project("Again", &["c"]),
        ];
        let root = tree(
            &projects,
            &[
                listed("a", true, &[]),
                listed("c", true, &[]),
                listed("b", true, &[]),
                listed("d", false, &[]),
                listed("e", true, &[]),
            ],
            false,
        );
        assert_eq!(
            labels(&rows(&root, &HashSet::new())),
            [
                (0, ROOT_LABEL),
                (1, NO_PROJECT),
                (2, "A"),
                (1, "Shop"),
                // The order the profiles are kept, not the project's.
                (2, "C"),
                (2, "B"),
                (1, "Ops"),
                (2, "E"),
            ]
        );
        assert!(root.find(&NodeId::Group(None)).is_some());
        assert!(root.find(&NodeId::Group(Some("Idle".into()))).is_none());
    }

    #[test]
    fn no_project_is_left_out_when_every_live_connection_has_one() {
        let root = tree(&[project("Shop", &["a"])], &[listed("a", true, &[])], false);
        assert_eq!(
            labels(&rows(&root, &HashSet::new())),
            [(0, ROOT_LABEL), (1, "Shop"), (2, "A")]
        );
    }

    #[test]
    fn consoles_keep_the_order_they_are_given_and_name_their_profile() {
        let root = tree(
            &[],
            &[listed("a", true, &[(3, "report.sql"), (0, "New Query")])],
            false,
        );
        let rows = rows(&root, &HashSet::new());
        assert_eq!(
            rows[2].id,
            NodeId::Console {
                profile: "a".into(),
                tab: 3
            }
        );
        assert_eq!(rows[3].label, "New Query");
        assert_eq!(rows[3].expanded, None, "a console has nothing to open");
    }

    #[test]
    fn a_connections_colour_tints_it_and_its_consoles_and_nothing_else() {
        let mut coloured = listed("a", true, &[(0, "New Query")]);
        coloured.color = Some(ConnectionColor::Red);
        let root = tree(&[project("P", &["a"])], &[coloured], false);
        let colours: Vec<_> = rows(&root, &HashSet::new())
            .into_iter()
            .map(|row| row.color)
            .collect();
        assert_eq!(
            colours,
            [
                None,
                None,
                Some(ConnectionColor::Red),
                Some(ConnectionColor::Red)
            ]
        );
    }

    #[test]
    fn a_collapsed_node_hides_what_is_under_it_and_says_it_is_folded() {
        let root = tree(&[], &[listed("a", true, &[(0, "New Query")])], false);
        let collapsed = HashSet::from([NodeId::Connection("a".into())]);
        let rows = rows(&root, &collapsed);
        assert_eq!(labels(&rows), [(0, ROOT_LABEL), (1, "A")]);
        assert_eq!(rows[1].expanded, Some(false));
        assert_eq!(rows[0].expanded, Some(true));
    }

    #[test]
    fn showing_idle_lists_a_disconnected_connection_with_tabs_dimmed() {
        let listed = [
            listed("idle", false, &[(0, "New Query")]),
            listed("empty", false, &[]),
            listed("live", true, &[(0, "New Query")]),
        ];
        let root = tree(&[], &listed, true);
        let rows = rows(&root, &HashSet::new());
        assert_eq!(
            labels(&rows),
            [
                (0, ROOT_LABEL),
                (1, "IDLE"),
                (2, "New Query"),
                (1, "LIVE"),
                (2, "New Query"),
            ],
            "one with no tab open has nothing to show, and stays out"
        );
        let idle: Vec<bool> = rows.iter().map(|row| row.idle).collect();
        assert_eq!(idle, [false, true, true, false, false]);
    }

    #[test]
    fn showing_idle_keeps_a_group_whose_only_member_is_idle() {
        let root = tree(
            &[project("Shop", &["a"])],
            &[listed("a", false, &[(0, "New Query")])],
            true,
        );
        assert_eq!(
            labels(&rows(&root, &HashSet::new())),
            [(0, ROOT_LABEL), (1, "Shop"), (2, "A"), (3, "New Query")]
        );
    }

    #[test]
    fn collapse_all_folds_everything_with_children_but_the_root() {
        let root = tree(
            &[project("Shop", &["a"])],
            &[
                listed("a", true, &[(0, "New Query")]),
                listed("b", true, &[]),
                listed("c", true, &[(1, "report.sql")]),
            ],
            false,
        );
        let folded = foldable(&root);
        assert_eq!(
            folded,
            HashSet::from([
                NodeId::Group(None),
                NodeId::Group(Some("Shop".into())),
                NodeId::Connection("a".into()),
                NodeId::Connection("c".into()),
            ]),
            "a connection with no console has nothing to fold"
        );
        assert_eq!(
            labels(&rows(&root, &folded)),
            [(0, ROOT_LABEL), (1, NO_PROJECT), (1, "Shop")]
        );
        // Expand All is the empty set: every node open again.
        assert_eq!(rows(&root, &HashSet::new()).len(), 8);
    }

    #[test]
    fn a_nodes_ancestors_run_from_the_root_to_its_parent() {
        let root = tree(
            &[project("Shop", &["a"])],
            &[listed("a", true, &[(0, "New Query")])],
            false,
        );
        let console = NodeId::Console {
            profile: "a".into(),
            tab: 0,
        };
        assert_eq!(
            root.ancestors(&console),
            Some(vec![
                NodeId::Root,
                NodeId::Group(Some("Shop".into())),
                NodeId::Connection("a".into()),
            ])
        );
        assert_eq!(root.ancestors(&NodeId::Root), Some(Vec::new()));
        assert_eq!(root.ancestors(&NodeId::Connection("gone".into())), None);
    }

    #[test]
    fn a_console_and_its_connection_name_the_same_profile() {
        assert_eq!(NodeId::Connection("a".into()).profile(), Some("a"));
        assert_eq!(
            NodeId::Console {
                profile: "a".into(),
                tab: 2
            }
            .profile(),
            Some("a")
        );
        assert_eq!(NodeId::Root.profile(), None);
        assert_eq!(NodeId::Group(None).profile(), None);
    }

    #[test]
    fn unsaved_tabs_are_numbered_from_the_second() {
        assert_eq!(unsaved_label(0), "New Query");
        assert_eq!(unsaved_label(2), "New Query 3");
    }

    #[test]
    fn an_open_transaction_marks_its_connection_and_consoles_and_nothing_else() {
        let mut open = listed("a", true, &[(0, "New Query"), (1, "report.sql")]);
        open.in_transaction = true;
        open.consoles[0].in_transaction = true;
        let root = tree(
            &[project("P", &["a", "b"])],
            &[open, listed("b", true, &[(0, "New Query")])],
            false,
        );
        let marked: Vec<_> = rows(&root, &HashSet::new())
            .into_iter()
            .map(|row| (row.label, row.in_transaction))
            .collect();
        assert_eq!(
            marked,
            [
                (ROOT_LABEL.to_string(), false),
                ("P".to_string(), false),
                ("A".to_string(), true),
                ("New Query".to_string(), true),
                ("report.sql".to_string(), false),
                ("B".to_string(), false),
                ("New Query".to_string(), false),
            ]
        );
    }

    #[test]
    fn the_tx_control_is_idle_without_a_connection_or_console_selected() {
        let all = [listed("a", true, &[(0, "New Query")])];
        assert_eq!(tx_control(&all, None), TxControl::Idle);
        assert_eq!(tx_control(&all, Some(&NodeId::Root)), TxControl::Idle);
        assert_eq!(
            tx_control(&all, Some(&NodeId::Group(None))),
            TxControl::Idle
        );
        // A selection whose connection or tab has gone.
        assert_eq!(
            tx_control(&all, Some(&NodeId::Connection("gone".into()))),
            TxControl::Idle
        );
        assert_eq!(
            tx_control(
                &all,
                Some(&NodeId::Console {
                    profile: "a".into(),
                    tab: 9
                })
            ),
            TxControl::Idle
        );
        let idle = TxControl::Idle;
        assert!(!idle.can_toggle() && !idle.can_commit() && !idle.can_roll_back());
        assert!(idle.reason().is_some());
    }

    #[test]
    fn the_tx_control_drives_the_connections_own_transaction() {
        let mut a = listed("a", true, &[(4, "New Query")]);
        let console = NodeId::Console {
            profile: "a".into(),
            tab: 4,
        };
        let control = tx_control(std::slice::from_ref(&a), Some(&console));
        assert_eq!(
            control,
            TxControl::Ready {
                profile: "a".into(),
                console: Some(4),
                tx: a.tx,
            }
        );
        assert!(control.can_toggle(), "auto-commit can always be switched");
        assert!(
            !control.can_commit() && !control.can_roll_back(),
            "nothing is open"
        );

        a.tx.open = true;
        let control = tx_control(
            std::slice::from_ref(&a),
            Some(&NodeId::Connection("a".into())),
        );
        assert!(matches!(control, TxControl::Ready { console: None, .. }));
        assert!(control.can_commit() && control.can_roll_back());
        assert_eq!(control.reason(), None);

        a.tx.failed = true;
        let control = tx_control(std::slice::from_ref(&a), Some(&console));
        assert!(
            !control.can_commit(),
            "a failed transaction is only rolled back"
        );
        assert!(control.can_roll_back());
    }

    #[test]
    fn the_tx_control_says_why_a_bound_console_or_an_engine_without_one_has_none() {
        let mut a = listed("a", true, &[(0, "New Query")]);
        a.consoles[0].bound = Some("sales".into());
        let control = tx_control(
            std::slice::from_ref(&a),
            Some(&NodeId::Console {
                profile: "a".into(),
                tab: 0,
            }),
        );
        assert_eq!(
            control.reason(),
            Some("Bound to sales: its session auto-commits")
        );
        assert!(!control.can_toggle());

        let mut redis = listed("r", true, &[]);
        redis.engine = "Redis".into();
        redis.tx.supported = false;
        let control = tx_control(&[redis], Some(&NodeId::Connection("r".into())));
        assert_eq!(
            control.reason(),
            Some("Redis has no transaction to hold open")
        );
        assert!(!control.can_toggle());
    }
}
