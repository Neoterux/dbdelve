//! A project's queries: `.sql` files in a folder of the project's own, named
//! and renamed in the palette rather than through the system's file dialog.
//!
//! Every group has a folder under the queries folder: No project's is the
//! queries folder itself, a project's the subfolder named after it. Ctrl+S on
//! a tab never saved names it there; the group's row in the sidebar lists
//! what is there, to open on one of its connections or rename, and starts a
//! new query on one.

use std::path::{Path, PathBuf};

use gpui::{SharedString, WeakEntity};
use gpui_component::menu::{PopupMenu, PopupMenuItem};

use super::*;
use crate::sql_file;

/// The queries folder, in the user's Documents.
pub(crate) const QUERIES_FOLDER: &str = "DBDelve Queries";

/// What the palette's name field names, held here because the palette's mode
/// is a plain value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QueryNaming {
    /// Tab `tab` of connection `profile`, never saved, written into `folder`.
    Save {
        profile: String,
        tab: u64,
        folder: PathBuf,
    },
    /// The file at `path`, renamed where it is.
    Rename { path: PathBuf },
}

impl QueryNaming {
    /// The folder the name is taken in.
    pub(crate) fn folder(&self) -> Option<&Path> {
        match self {
            QueryNaming::Save { folder, .. } => Some(folder),
            QueryNaming::Rename { path } => path.parent(),
        }
    }

    /// The query's name now, on a rename.
    pub(crate) fn renaming(&self) -> Option<String> {
        match self {
            QueryNaming::Save { .. } => None,
            QueryNaming::Rename { path } => Some(query_name(path)),
        }
    }
}

/// The queries folder: `~/Documents/DBDelve Queries`.
pub(crate) fn queries_root() -> Option<PathBuf> {
    crate::store::home()
        .ok()
        .map(|home| home.join("Documents").join(QUERIES_FOLDER))
}

/// The folder of a group's queries under `root`: `root` itself for No
/// project, a subfolder named after the project otherwise.
pub(crate) fn group_folder_in(root: &Path, project: Option<&str>) -> PathBuf {
    match project {
        None => root.to_path_buf(),
        Some(name) => root.join(crate::store::path_component(name)),
    }
}

/// A query's name: its file's, less `.sql`.
pub(crate) fn query_name(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The `.sql` files directly in `folder`, by name. A folder not made yet
/// holds none.
///
/// ponytail: read on the window's thread as the menu opens; a group's folder
/// is a handful of files, but one on a stalled mount holds the menu.
pub(crate) fn queries_in(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("sql"))
        })
        .collect();
    found.sort_by_key(|path| query_name(path).to_lowercase());
    found
}

impl Workspace {
    /// The folder a group's queries are saved in.
    pub(crate) fn group_folder(&self, project: Option<&str>) -> Option<PathBuf> {
        queries_root().map(|root| group_folder_in(&root, project))
    }

    /// The connections in a group, by id and name, in the sidebar's order.
    pub(crate) fn group_connections(&self, project: Option<&str>) -> Vec<(String, String)> {
        self.profiles
            .iter()
            .filter(|profile| self.group_of(&profile.id) == project)
            .map(|profile| (profile.id.clone(), profile.name.clone()))
            .collect()
    }

    /// Ctrl+S on a tab never saved: its name, in the palette, for the folder
    /// of its connection's group. `false` where there is no folder to save
    /// into, for the system's dialog to take over.
    pub(crate) fn name_query_to_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(profile) = self.profile() else {
            return false;
        };
        let Some(tab) = profile.session.active_query_tab() else {
            return false;
        };
        let (profile_id, tab) = (profile.id.clone(), tab.id);
        let project = self.group_of(&profile_id).map(str::to_string);
        let Some(folder) = self.group_folder(project.as_deref()) else {
            return false;
        };
        self.query_naming = Some(QueryNaming::Save {
            profile: profile_id,
            tab,
            folder,
        });
        self.open_palette(PaletteMode::NameQuery, window, cx);
        true
    }

    /// Rename…, from a group's menu: the file's new name, in the palette.
    pub(crate) fn name_query_to_rename(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.query_naming = Some(QueryNaming::Rename { path });
        self.open_palette(PaletteMode::NameQuery, window, cx);
    }

    /// The names the palette's field must not take: the queries already in
    /// the folder being named in.
    pub(crate) fn query_names_taken(&self) -> Vec<String> {
        self.query_naming
            .as_ref()
            .and_then(QueryNaming::folder)
            .map(|folder| {
                queries_in(folder)
                    .iter()
                    .map(|path| query_name(path))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The name typed in the palette, for what it was opened to name.
    pub(crate) fn finish_query_naming(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(naming) = self.query_naming.take() else {
            return;
        };
        let result = match naming {
            QueryNaming::Save {
                profile,
                tab,
                folder,
            } => self.save_query_named(&profile, tab, &folder, &name, cx),
            QueryNaming::Rename { path } => self.rename_query_file(&path, &name, cx),
        };
        if let Err(message) = result {
            self.note(message, cx);
        }
        cx.notify();
    }

    fn save_query_named(
        &mut self,
        profile: &str,
        tab: u64,
        folder: &Path,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if let Some(refusal) = crate::session::query_name_refusal(name, None, &[]) {
            return Err(refusal);
        }
        let path = folder.join(format!("{name}.sql"));
        if path.exists() {
            return Err(format!("A query named {name} already exists."));
        }
        sql_file::create_dirs(folder)
            .map_err(|error| format!("The folder for its queries was not made: {error}."))?;
        self.save_tab(profile, tab, sql_file::canonical(&path), cx)
    }

    /// Renames the file at `path` to `name` in its folder, and moves what
    /// knows it by its path along: the tab bound to it and every connection's
    /// list of files.
    pub(crate) fn rename_query_file(
        &mut self,
        path: &Path,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let old = query_name(path);
        let keeping = Some(old.as_str());
        if let Some(refusal) = crate::session::query_name_refusal(name, keeping, &[]) {
            return Err(refusal);
        }
        let Some(folder) = path.parent() else {
            return Err(format!("{old} is not in a folder."));
        };
        let to = folder.join(format!("{name}.sql"));
        // Only a change of case may land on a name that is there already.
        if to.exists() && !old.eq_ignore_ascii_case(name) {
            return Err(format!("A query named {name} already exists."));
        }
        std::fs::rename(path, &to).map_err(|error| format!("{old} was not renamed: {error}."))?;
        let to = sql_file::canonical(&to);
        let from = sql_file::canonical(path);
        for profile in &mut self.profiles {
            let mut moved = false;
            for listed in profile
                .recent_files
                .iter_mut()
                .chain(&mut profile.recent_added)
            {
                if *listed == from {
                    *listed = to.clone();
                    moved = true;
                }
            }
            if moved {
                profile.recent_files_changed();
            }
            let Some(id) = profile.session.tab_on(&from) else {
                continue;
            };
            profile
                .session
                .rekey(&TabKey::File(from.clone()), TabKey::File(to.clone()));
            if let Some(file) = profile
                .session
                .query_tab_mut(id)
                .and_then(|tab| tab.file.as_mut())
            {
                file.path = to.clone();
                file.stamp = sql_file::stamp(&to).ok().flatten();
            }
        }
        let ids: Vec<String> = self.profiles.iter().map(|p| p.id.clone()).collect();
        for id in ids {
            self.refresh_query_library(&id, cx);
        }
        self.profiles_unsaved = true;
        self.remember_profiles(cx);
        self.note(format!("Renamed {old} to {name}."), cx);
        Ok(())
    }

    /// A project renamed takes its folder of queries along, unless one by the
    /// new name is there already.
    pub(crate) fn rename_group_folder(&mut self, old: &str, new: &str) {
        let (Some(from), Some(to)) = (self.group_folder(Some(old)), self.group_folder(Some(new)))
        else {
            return;
        };
        if from == to || !from.is_dir() || to.exists() {
            return;
        }
        if let Err(error) = std::fs::rename(&from, &to) {
            tracing::debug!(%error, "a project's folder of queries was not renamed");
        }
    }

    /// New Query on connection `profile`, from a group's menu.
    pub(crate) fn new_query_on(
        &mut self,
        profile: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.make_front(profile, cx) {
            self.new_query(&NewQuery, window, cx);
        }
    }

    /// A group's saved query, opened on connection `profile`.
    pub(crate) fn open_query_on(
        &mut self,
        profile: &str,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.make_front(profile, cx) {
            self.open_listed_file(path, window, cx);
        }
    }
}

/// A menu row that acts on the workspace.
fn act(
    label: impl Into<SharedString>,
    workspace: &WeakEntity<Workspace>,
    act: impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) -> PopupMenuItem {
    let workspace = workspace.clone();
    PopupMenuItem::new(label).on_click(move |_, window, cx| {
        _ = workspace.update(cx, |workspace, cx| act(workspace, window, cx));
    })
}

/// One row per connection, or the bare `label` where there is only one.
/// `act` is given the connection's id.
fn on_each_connection(
    menu: PopupMenu,
    label: &str,
    connections: &[(String, String)],
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
    act_on: fn(&mut Workspace, &str, &mut Window, &mut Context<Workspace>),
) -> PopupMenu {
    match connections {
        [] => menu.item(PopupMenuItem::new(label.to_string()).disabled(true)),
        [(id, _)] => {
            let id = id.clone();
            menu.item(act(
                label.to_string(),
                workspace,
                move |workspace, window, cx| act_on(workspace, &id, window, cx),
            ))
        }
        several => {
            let (connections, workspace) = (several.to_vec(), workspace.clone());
            let submenu = PopupMenu::build(window, cx, move |submenu, _, _| {
                connections.iter().fold(submenu, |submenu, (id, name)| {
                    let id = id.clone();
                    submenu.item(act(
                        name.clone(),
                        &workspace,
                        move |workspace, window, cx| act_on(workspace, &id, window, cx),
                    ))
                })
            });
            menu.item(PopupMenuItem::submenu(label.to_string(), submenu))
        }
    }
}

/// What a group's row offers on a right click: a new query on one of its
/// connections, and each query saved in its folder, to open on one or rename.
pub(super) fn group_menu(
    menu: PopupMenu,
    connections: Vec<(String, String)>,
    folder: Option<PathBuf>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> PopupMenu {
    let menu = on_each_connection(
        menu,
        "New Query",
        &connections,
        workspace,
        window,
        cx,
        |workspace, id, window, cx| workspace.new_query_on(id, window, cx),
    );
    let Some(folder) = folder else {
        return menu;
    };
    let queries = queries_in(&folder);
    let menu = menu.separator().label("Saved Queries");
    let menu = match queries.is_empty() {
        true => menu.item(PopupMenuItem::new("None saved yet").disabled(true)),
        false => queries.into_iter().fold(menu, |menu, path| {
            let (connections, workspace) = (connections.clone(), workspace.clone());
            let label = query_name(&path);
            let submenu = PopupMenu::build(window, cx, move |submenu, _, _| {
                let submenu = connections.iter().fold(submenu, |submenu, (id, name)| {
                    let (id, path) = (id.clone(), path.clone());
                    let label = match connections.len() {
                        1 => "Open".to_string(),
                        _ => format!("Open on {name}"),
                    };
                    submenu.item(act(label, &workspace, move |workspace, window, cx| {
                        workspace.open_query_on(&id, path.clone(), window, cx)
                    }))
                });
                let renames = path.clone();
                submenu.separator().item(act(
                    "Rename…",
                    &workspace,
                    move |workspace, window, cx| {
                        workspace.name_query_to_rename(renames.clone(), window, cx)
                    },
                ))
            });
            menu.item(PopupMenuItem::submenu(label, submenu))
        }),
    };
    menu.separator()
        .item(act(
            "Open Queries Folder",
            workspace,
            move |_, _, cx| match sql_file::create_dirs(&folder) {
                Ok(()) => cx.open_with_system(&folder),
                Err(error) => tracing::debug!(%error, "the queries folder was not made"),
            },
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_project_saves_in_the_queries_folder_and_a_project_in_its_own() {
        let root = Path::new("/q");
        assert_eq!(group_folder_in(root, None), PathBuf::from("/q"));
        assert_eq!(group_folder_in(root, Some("Ops")), PathBuf::from("/q/Ops"));
    }

    #[test]
    fn a_folder_lists_its_sql_files_by_name_and_nothing_else() {
        let dir =
            std::env::temp_dir().join(format!("dbdelve-group-queries-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Ops.sql")).expect("a folder");
        for name in ["b.sql", "A.SQL", "notes.txt"] {
            std::fs::write(dir.join(name), "").expect("written");
        }
        let names: Vec<String> = queries_in(&dir).iter().map(|p| query_name(p)).collect();
        _ = std::fs::remove_dir_all(&dir);
        assert_eq!(names, ["A", "b"]);
        assert!(queries_in(&dir.join("missing")).is_empty());
    }
}
