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
    /// Whether it has a live session. Only those are listed.
    pub(crate) connected: bool,
    /// Its open query tabs, in strip order.
    pub(crate) consoles: Vec<Console>,
}

/// An open query tab, by its id and the name its chip shows.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Console {
    pub(crate) tab: u64,
    pub(crate) title: String,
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Node {
    pub(crate) id: NodeId,
    pub(crate) label: String,
    /// The connection's colour, on its own row and its consoles'.
    pub(crate) color: Option<ConnectionColor>,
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
}

/// The whole tree: the root, then the groups as the sidebar draws them (No
/// project first, and only while a project exists; with none, the
/// connections hang from the root itself), then each connected connection in
/// the order the profiles are kept, then its consoles. A group with nothing
/// connected in it is left out: the dock lists what is running, not what is
/// configured.
pub(crate) fn tree(projects: &[StoredProject], listed: &[Listed]) -> Node {
    // One bucket per project and the first for the connections in none. A
    // connection a second project also names stays under the first, as it
    // does in the sidebar.
    let mut buckets: Vec<Vec<Node>> = vec![Vec::new(); projects.len() + 1];
    for connection in listed.iter().filter(|connection| connection.connected) {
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
                children: members,
            })
            .collect()
    };
    Node {
        id: NodeId::Root,
        label: ROOT_LABEL.to_string(),
        color: None,
        children,
    }
}

fn connection_node(connection: &Listed) -> Node {
    Node {
        id: NodeId::Connection(connection.id.clone()),
        label: connection.name.clone(),
        color: connection.color,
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
    /// `None` for a row with nothing under it, which draws no chevron.
    pub(crate) expanded: Option<bool>,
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
        expanded: (!node.children.is_empty()).then_some(open),
    });
    if open {
        for child in &node.children {
            push_rows(child, depth + 1, collapsed, rows);
        }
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
                })
                .collect(),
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
        let root = tree(&[], &[listed("a", true, &[(0, "New Query")])]);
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
        let root = tree(&[project("Shop", &["a"])], &[listed("a", true, &[])]);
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
        let root = tree(&[project("P", &["a"])], &[coloured]);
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
        let root = tree(&[], &[listed("a", true, &[(0, "New Query")])]);
        let collapsed = HashSet::from([NodeId::Connection("a".into())]);
        let rows = rows(&root, &collapsed);
        assert_eq!(labels(&rows), [(0, ROOT_LABEL), (1, "A")]);
        assert_eq!(rows[1].expanded, Some(false));
        assert_eq!(rows[0].expanded, Some(true));
    }

    #[test]
    fn unsaved_tabs_are_numbered_from_the_second() {
        assert_eq!(unsaved_label(0), "New Query");
        assert_eq!(unsaved_label(2), "New Query 3");
    }
}
