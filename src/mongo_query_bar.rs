//! Compass-style query options bar for collection preview tabs.
//!
//! Lives on `ObjectBody::Relation` for engines where `Engine::supports_query_options`
//! is true. Every option here feeds into `filter::relation_sql_with_options`,
//! which regenerates the statement from visible controls and gates it through
//! `sql::is_generated_select` before anything leaves the machine.

use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, Context, Entity, Focusable, IntoElement, ParentElement,
    SharedString, Styled, StyledText, Window, div, prelude::FluentBuilder, px,
};
use gpui_component::{
    ActiveTheme, Icon,
    input::{CompletionProvider, EditorState, Input, InputEvent, InputState},
    menu::DropdownMenu,
};

use crate::{
    Workspace,
    actions::{
        AddSortField, ApplyQueryOptions, ClearProjection, CopyGeneratedQuery, OpenGeneratedQuery,
        RemoveSortField, ResetQueryOptions, SetQueryCollation, SetQueryHint, ToggleProjectionField,
        ToggleProjectionMode, ToggleQueryOptions, ToggleSortField,
    },
    db::{self, Engine},
    explorer::MAX_ROW_LIMIT,
    icons::icon as icon_path,
    mql::{
        self,
        browse::{
            FindOptions, collation_presets, contains_js_operator, projection_document,
            projection_entries, projection_fields, quoted_string, raw_document, raw_hint,
        },
        lsp::FragmentKind,
    },
    session::StructureState,
    sql::SortKey,
    theme::{Theme, fonts, layout},
    ui::{Code, Control, Tone, button, code_highlights, icon_button, icon_label_button},
    views::FilterValue,
};

/// State for the Compass-style query options drawer on a collection relation tab.
#[derive(Clone)]
pub(crate) struct MongoQueryBar {
    pub(crate) expanded: bool,
    pub(crate) projection: Entity<EditorState>,
    pub(crate) projection_applied: String,
    pub(crate) hint: Entity<InputState>,
    pub(crate) hint_applied: String,
    pub(crate) collation: Entity<EditorState>,
    pub(crate) collation_applied: String,
    pub(crate) max_time_ms: Entity<InputState>,
    pub(crate) max_time_ms_applied: Option<u64>,
    pub(crate) skip_input: Entity<InputState>,
    pub(crate) limit_input: Entity<InputState>,
    /// Last `offset` synced into `skip_input`, matching `Session::page_shown`.
    pub(crate) skip_shown: usize,
    /// Last `limit` synced into `limit_input`, matching `Session::page_shown`.
    pub(crate) limit_shown: Option<usize>,
}

impl MongoQueryBar {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        engine: Engine,
        id: u64,
        limit: Option<usize>,
        offset: usize,
        projection_completions: Option<Rc<dyn CompletionProvider>>,
        collation_completions: Option<Rc<dyn CompletionProvider>>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let language = engine.syntax().highlighter();
        let projection = new_code_input(
            language,
            r#"{"field": 1, "_id": 0}"#,
            projection_completions,
            FragmentKind::Projection,
            id,
            window,
            cx,
        );
        let collation = new_code_input(
            language,
            r#"{"locale": "en", "strength": 2}"#,
            collation_completions,
            FragmentKind::Collation,
            id,
            window,
            cx,
        );
        let hint = new_text_input("Index name or {field: 1}", "", id, window, cx);
        let max_time_ms = new_text_input("ms", "", id, window, cx);
        let skip_text = if offset > 0 {
            offset.to_string()
        } else {
            String::new()
        };
        let limit_text = limit.map(|n| n.to_string()).unwrap_or_default();
        let skip_input = new_text_input("0", &skip_text, id, window, cx);
        let limit_input = new_text_input("None", &limit_text, id, window, cx);

        Self {
            expanded: false,
            projection,
            projection_applied: String::new(),
            hint,
            hint_applied: String::new(),
            collation,
            collation_applied: String::new(),
            max_time_ms,
            max_time_ms_applied: None,
            skip_input,
            limit_input,
            skip_shown: offset,
            limit_shown: limit,
        }
    }

    pub(crate) fn applied_options(&self) -> FindOptions {
        FindOptions {
            projection: self.projection_applied.clone(),
            hint: self.hint_applied.clone(),
            collation: self.collation_applied.clone(),
            max_time_ms: self.max_time_ms_applied,
        }
    }

    /// Live preview options read from current inputs when valid, falling back
    /// to last-applied values so the preview strip stays readable as the user
    /// types.
    pub(crate) fn preview_options(&self, cx: &App) -> FindOptions {
        let proj_raw = self.projection.read(cx).value();
        let projection = match proj_raw.trim() {
            "" => String::new(),
            text => raw_document(text).unwrap_or_else(|| self.projection_applied.clone()),
        };
        let hint_raw = self.hint.read(cx).value();
        let hint = match hint_raw.trim() {
            "" => String::new(),
            text => raw_hint(text).unwrap_or_else(|| self.hint_applied.clone()),
        };
        let coll_raw = self.collation.read(cx).value();
        let collation = match coll_raw.trim() {
            "" => String::new(),
            text => raw_document(text).unwrap_or_else(|| self.collation_applied.clone()),
        };
        let ms_raw = self.max_time_ms.read(cx).value();
        let max_time_ms = match ms_raw.trim() {
            "" => None,
            text => text
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0)
                .or(self.max_time_ms_applied),
        };
        FindOptions {
            projection,
            hint,
            collation,
            max_time_ms,
        }
    }

    /// Whether any focusable field inside the Options drawer holds keyboard
    /// focus, so collapsing the drawer hands focus back cleanly.
    pub(crate) fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.projection.focus_handle(cx).is_focused(window)
            || self.hint.focus_handle(cx).is_focused(window)
            || self.collation.focus_handle(cx).is_focused(window)
            || self.max_time_ms.focus_handle(cx).is_focused(window)
            || self.skip_input.focus_handle(cx).is_focused(window)
            || self.limit_input.focus_handle(cx).is_focused(window)
    }

    /// Clears applied options and resets every drawer input (including skip to 0).
    pub(crate) fn reset(&mut self, window: &mut Window, cx: &mut Context<Workspace>) {
        self.projection_applied.clear();
        self.hint_applied.clear();
        self.collation_applied.clear();
        self.max_time_ms_applied = None;
        self.skip_shown = 0;
        self.projection
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.hint
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.collation
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.max_time_ms
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.skip_input
            .update(cx, |state, cx| state.set_value("", window, cx));
    }
}

fn new_code_input(
    language: &'static str,
    placeholder: &'static str,
    completions: Option<Rc<dyn CompletionProvider>>,
    kind: FragmentKind,
    id: u64,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<EditorState> {
    let editor = cx.new(|cx| {
        let mut state = EditorState::new(window, cx)
            .line_number(false)
            .folding(false)
            .indent_guides(false)
            .searchable(false)
            .soft_wrap(false)
            .submit_on_enter(true);
        state.set_highlighter(language, cx);
        state.set_placeholder(placeholder, window, cx);
        state.lsp_mut().completion_provider = completions;
        state
    });
    cx.subscribe(
        &editor,
        move |workspace, entity, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } => workspace.submit_query_options(id, cx),
            InputEvent::Change => workspace.refresh_query_option_diagnostics(id, &entity, kind, cx),
            _ => {}
        },
    )
    .detach();
    editor
}

fn new_text_input(
    placeholder: &'static str,
    initial: &str,
    id: u64,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<InputState> {
    let initial = initial.to_owned();
    let input = cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder(placeholder);
        if !initial.is_empty() {
            state.set_value(initial, window, cx);
        }
        state
    });
    cx.subscribe(&input, move |workspace, _, event: &InputEvent, cx| {
        if matches!(event, InputEvent::PressEnter { .. }) {
            workspace.submit_query_options(id, cx);
        }
    })
    .detach();
    input
}

/// Number of active query options shown on the toolbar's `Options (N)` badge:
/// projection, sort, hint, collation, and maxTimeMS.
pub(crate) fn active_option_count(options: &FindOptions, sort: &[SortKey]) -> usize {
    usize::from(!options.projection.trim().is_empty())
        + usize::from(!sort.is_empty())
        + usize::from(!options.hint.trim().is_empty())
        + usize::from(!options.collation.trim().is_empty())
        + usize::from(options.max_time_ms.is_some())
}

/// Toggles `field` in or out of a projection document.
///
/// Uniform inclusion (`1`) and exclusion (`0`) documents stay in their mode;
/// mixed plain documents (e.g. `{"name": 1, "_id": 0}`) keep existing entries
/// and add new fields in the dominant mode; unparseable or computed projections
/// reset to including `field`.
pub(crate) fn toggle_projection_field(current: &str, field: &str) -> String {
    if field.is_empty() || field.starts_with('$') {
        return current.to_owned();
    }
    if let Some((include, mut fields)) = projection_fields(current) {
        if let Some(pos) = fields.iter().position(|existing| existing == field) {
            fields.remove(pos);
        } else {
            fields.push(field.to_owned());
        }
        return projection_document(include, &fields);
    }
    if let Some(mut entries) = projection_entries(current) {
        if let Some(pos) = entries.iter().position(|(existing, _)| existing == field) {
            entries.remove(pos);
        } else {
            let mode = entries
                .iter()
                .find(|(name, _)| name != "_id")
                .is_none_or(|(_, included)| *included);
            entries.push((field.to_owned(), mode));
        }
        if entries.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = entries
            .into_iter()
            .map(|(name, included)| {
                let flag = if included { 1 } else { 0 };
                format!("{}: {flag}", quoted_string(&name))
            })
            .collect();
        return format!("{{{}}}", parts.join(", "));
    }
    projection_document(true, &[field.to_owned()])
}

/// Flips all fields in a uniform projection between include (`1`) and exclude (`0`).
pub(crate) fn toggle_projection_mode(current: &str) -> String {
    match projection_fields(current) {
        Some((include, fields)) if !fields.is_empty() => projection_document(!include, &fields),
        _ => current.to_owned(),
    }
}

/// Validates and normalizes all text fields in the Options drawer.
/// Returns a user-facing notice string on invalid input or forbidden JS operators.
pub(crate) fn parse_options_inputs(
    projection: &str,
    hint: &str,
    collation: &str,
    max_time_ms: &str,
    skip: &str,
    limit: &str,
) -> Result<(FindOptions, usize, Option<usize>), String> {
    let projection = match projection.trim() {
        "" => String::new(),
        text => match raw_document(text) {
            Some(valid) => valid,
            None if contains_js_operator(text) => {
                return Err(
                    "Projection cannot use server-side JavaScript ($where, $function, $accumulator)."
                        .into(),
                );
            }
            None => {
                return Err(
                    r#"Projection must be a valid document, e.g. {"name": 1, "_id": 0}."#.into(),
                );
            }
        },
    };
    let hint = match hint.trim() {
        "" => String::new(),
        text => match raw_hint(text) {
            Some(valid) => valid,
            None if contains_js_operator(text) => {
                return Err(
                    "Hint cannot use server-side JavaScript ($where, $function, $accumulator)."
                        .into(),
                );
            }
            None => {
                return Err(
                    r#"Hint must be an index name (e.g. email_1) or a key document (e.g. {"email": 1})."#
                        .into(),
                );
            }
        },
    };
    let collation = match collation.trim() {
        "" => String::new(),
        text => match raw_document(text) {
            Some(valid) => valid,
            None if contains_js_operator(text) => {
                return Err(
                    "Collation cannot use server-side JavaScript ($where, $function, $accumulator)."
                        .into(),
                );
            }
            None => {
                return Err(
                    r#"Collation must be a valid document, e.g. {"locale": "en", "strength": 2}."#
                        .into(),
                );
            }
        },
    };
    let max_time_ms = match max_time_ms.trim() {
        "" => None,
        text => match text.parse::<u64>() {
            Ok(ms) if ms > 0 => Some(ms),
            _ => return Err("MaxTimeMS must be a positive integer in milliseconds.".into()),
        },
    };
    let skip = match skip.trim() {
        "" => 0,
        text => text
            .parse::<usize>()
            .map_err(|_| "Skip must be a non-negative integer.".to_owned())?,
    };
    let limit = match limit.trim() {
        "" => None,
        text => match text.parse::<usize>() {
            Ok(n) if (1..=MAX_ROW_LIMIT).contains(&n) => Some(n),
            _ => return Err("Limit must be a positive integer, or empty for no limit.".into()),
        },
    };
    Ok((
        FindOptions {
            projection,
            hint,
            collation,
            max_time_ms,
        },
        skip,
        limit,
    ))
}

/// Writable top-level field names gathered from the loaded collection structure
/// and the currently displayed grid columns, deduplicated in display order.
pub(crate) fn available_fields(structure: &StructureState, columns: &[db::Column]) -> Vec<String> {
    let mut fields = Vec::new();
    let mut push = |name: &str| {
        if mql::writable_field(name) && !fields.iter().any(|existing| existing == name) {
            fields.push(name.to_owned());
        }
    };
    if let StructureState::Loaded(loaded) = structure {
        for column in &loaded.columns {
            push(&column.name);
        }
    }
    for column in columns {
        push(&column.name);
    }
    fields
}

/// Whether `applied_hint` names `index_name` as a quoted string literal.
pub(crate) fn hint_matches_index(applied_hint: &str, index_name: &str) -> bool {
    applied_hint.trim() == quoted_string(index_name)
}

/// Readable menu label for a collection index: `name (col1, col2)` when key
/// columns are known, else `name`.
pub(crate) fn format_index_label(index: &db::Index) -> String {
    if index.columns.is_empty() {
        index.name.clone()
    } else {
        format!("{} ({})", index.name, index.columns.join(", "))
    }
}

/// The `Options` toggle button shown on the filter toolbar for engines where
/// `Engine::supports_query_options` is true.
pub(crate) fn render_options_button(bar: &MongoQueryBar, sort: &[SortKey], t: Theme) -> AnyElement {
    let count = active_option_count(&bar.applied_options(), sort);
    let label = match count {
        0 => "Options".to_owned(),
        n => format!("Options ({n})"),
    };
    let chevron = if bar.expanded {
        icon_path::CHEVRON_UP
    } else {
        icon_path::CHEVRON_DOWN
    };
    let tone = if bar.expanded || count > 0 {
        Tone::Primary
    } else {
        Tone::Quiet
    };
    let button = icon_label_button(
        "toggle-query-options",
        icon_path::SLIDERS,
        label,
        tone,
        Control::Compact,
        t,
    )
    .tooltip("Toggle query options (Projection, Sort, Hint, Collation, Skip, Limit)")
    .child(
        Icon::empty()
            .path(chevron)
            .size(px(layout::chrome(layout::ICON_SIZE)))
            .text_color(if bar.expanded || count > 0 {
                t.text
            } else {
                t.text_faint
            }),
    )
    .on_click(|_, window, cx| {
        window.dispatch_action(Box::new(ToggleQueryOptions), cx);
    });
    // With the drawer closed its Find button is out of sight, so the toolbar
    // carries one: a filter can be run without opening the options first.
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .child(button)
        .when(!bar.expanded, |row| {
            row.child(render_find_button("query-bar-find-collapsed", t))
        })
        .into_any_element()
}

/// Runs the pending filters and options, from the drawer or the toolbar.
fn render_find_button(id: &'static str, t: Theme) -> impl IntoElement {
    icon_label_button(
        id,
        icon_path::RUN,
        "Find",
        Tone::Primary,
        Control::Compact,
        t,
    )
    .tooltip("Apply pending filters and options")
    .on_click(|_, window, cx| {
        window.dispatch_action(Box::new(ApplyQueryOptions), cx);
    })
}

/// The expanded Compass-style query options drawer: Projection, Visual Sort
/// Builder, Collation, Hint + MaxTimeMS/Skip/Limit, and the inspectable
/// generated query preview strip.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_drawer(
    bar: &MongoQueryBar,
    engine: Engine,
    schema: &str,
    relation: &str,
    filter: &str,
    sort: &[SortKey],
    limit: Option<usize>,
    offset: usize,
    structure: &StructureState,
    columns: &[db::Column],
    t: Theme,
    cx: &App,
) -> AnyElement {
    let fields = available_fields(structure, columns);
    let current_entries = projection_entries(&bar.projection_applied).unwrap_or_default();
    let uniform_projection = projection_fields(&bar.projection_applied);
    let label_width = px(layout::chrome(64.0));

    let preview_opts = bar.preview_options(cx);
    let preview_sql = crate::filter::relation_sql_with_options(
        engine,
        schema,
        relation,
        filter,
        sort,
        Some(&preview_opts),
        limit,
        offset,
    );
    let highlights = code_highlights(
        &preview_sql,
        engine.syntax(),
        Code::Statement,
        &cx.theme().highlight_theme,
    );

    let field_label = |text: &'static str| {
        div()
            .w(label_width)
            .flex_shrink_0()
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_muted)
            .child(text)
    };

    // Row 1: Project + Fields… dropdown
    let projection_row = div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .child(field_label("Project"))
        .child(FilterValue {
            editor: bar.projection.clone(),
            raw: true,
        })
        .child(
            button(
                "projection-fields",
                "Fields…",
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .child(
                Icon::empty()
                    .path(icon_path::CHEVRON_DOWN)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(t.text_faint),
            )
            .dropdown_menu({
                let fields = fields.clone();
                let current_entries = current_entries.clone();
                let has_projection = !bar.projection_applied.trim().is_empty();
                let mode_label = match &uniform_projection {
                    Some((false, list)) if !list.is_empty() => Some("Switch to Include (1)"),
                    Some((true, list)) if !list.is_empty() => Some("Switch to Exclude (0)"),
                    _ => None,
                };
                move |menu, _, _| {
                    let menu = menu.scrollable(true).max_h(px(layout::MENU_MAX_HEIGHT));
                    let menu = if fields.is_empty() {
                        menu.menu_with_disabled(
                            "No fields discovered",
                            Box::new(ClearProjection),
                            true,
                        )
                    } else {
                        fields.iter().fold(menu, |menu, name| {
                            let checked =
                                current_entries.iter().any(|(existing, _)| existing == name);
                            menu.menu_with_check(
                                name.clone(),
                                checked,
                                Box::new(ToggleProjectionField {
                                    field: name.clone(),
                                }),
                            )
                        })
                    };
                    let menu = match mode_label {
                        Some(label) => menu.separator().menu(label, Box::new(ToggleProjectionMode)),
                        None => menu,
                    };
                    if has_projection {
                        menu.separator()
                            .menu("Clear projection", Box::new(ClearProjection))
                    } else {
                        menu
                    }
                }
            }),
        );

    // Row 2: Visual Sort Builder (chips + "+ Sort field" dropdown)
    let sort_row = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(layout::SPACE_XS))
        .child(field_label("Sort"))
        .children(sort.iter().enumerate().map(|(index, key)| {
            let name = engine.unquote_identifier(&key.expression);
            let arrow = if key.ascending { "↑" } else { "↓" };
            div()
                .flex()
                .items_center()
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.element_active)
                .border_1()
                .border_color(t.border)
                .child(
                    button(
                        ("sort-chip-toggle", index),
                        format!("{name} {arrow}"),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip(if key.ascending {
                        "Ascending (1) — click for descending (-1)"
                    } else {
                        "Descending (-1) — click for ascending (1)"
                    })
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(Box::new(ToggleSortField { index }), cx);
                    }),
                )
                .child(
                    icon_button(
                        ("sort-chip-remove", index),
                        icon_path::CLOSE,
                        Tone::Quiet,
                        Control::Inline,
                        t,
                    )
                    .tooltip("Remove sort field")
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(Box::new(RemoveSortField { index }), cx);
                    }),
                )
        }))
        .child(
            button(
                "add-sort-field",
                "+ Sort field",
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .child(
                Icon::empty()
                    .path(icon_path::CHEVRON_DOWN)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(t.text_faint),
            )
            .dropdown_menu({
                let fields = fields.clone();
                let active_sorts: Vec<String> = sort
                    .iter()
                    .map(|k| engine.unquote_identifier(&k.expression))
                    .collect();
                move |menu, _, _| {
                    let menu = menu.scrollable(true).max_h(px(layout::MENU_MAX_HEIGHT));
                    if fields.is_empty() {
                        menu.menu_with_disabled(
                            "No fields discovered",
                            Box::new(AddSortField {
                                field: String::new(),
                            }),
                            true,
                        )
                    } else {
                        fields.iter().fold(menu, |menu, name| {
                            let checked = active_sorts.iter().any(|s| s == name);
                            menu.menu_with_check(
                                name.clone(),
                                checked,
                                Box::new(AddSortField {
                                    field: name.clone(),
                                }),
                            )
                        })
                    }
                }
            }),
        );

    // Row 3: Collation + Presets dropdown
    let collation_row = div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .child(field_label("Collation"))
        .child(FilterValue {
            editor: bar.collation.clone(),
            raw: true,
        })
        .child(
            button(
                "collation-presets",
                "Presets",
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .child(
                Icon::empty()
                    .path(icon_path::CHEVRON_DOWN)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(t.text_faint),
            )
            .dropdown_menu({
                let current = bar.collation_applied.trim().to_owned();
                move |menu, _, _| {
                    collation_presets().iter().fold(menu, |menu, (label, doc)| {
                        menu.menu_with_check(
                            *label,
                            current == *doc,
                            Box::new(SetQueryCollation {
                                collation: (*doc).to_owned(),
                            }),
                        )
                    })
                }
            }),
        );

    // Row 4: Hint + Indexes dropdown + MaxTimeMS + Skip + Limit
    let indexes: Vec<(String, String)> = match structure {
        StructureState::Loaded(loaded) => loaded
            .indexes
            .iter()
            .map(|index| (index.name.clone(), format_index_label(index)))
            .collect(),
        _ => Vec::new(),
    };
    let structure_loading = matches!(structure, StructureState::Loading);

    let hint_and_limits_row = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(layout::SPACE_XS))
        .child(field_label("Hint"))
        .child(
            compact_input(&bar.hint, None, t, cx)
                .flex_1()
                .min_w(px(layout::chrome(120.0))),
        )
        .child(
            button("hint-indexes", "Hint", Tone::Quiet, Control::Compact, t)
                .child(
                    Icon::empty()
                        .path(icon_path::CHEVRON_DOWN)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.text_faint),
                )
                .dropdown_menu({
                    let current = bar.hint_applied.clone();
                    move |menu, _, _| {
                        let menu = menu
                            .scrollable(true)
                            .max_h(px(layout::MENU_MAX_HEIGHT))
                            .menu_with_check(
                                "Auto (planner)",
                                current.trim().is_empty(),
                                Box::new(SetQueryHint {
                                    hint: String::new(),
                                }),
                            );
                        if !indexes.is_empty() {
                            indexes
                                .iter()
                                .fold(menu.separator(), |menu, (name, label)| {
                                    menu.menu_with_check(
                                        label.clone(),
                                        hint_matches_index(&current, name),
                                        Box::new(SetQueryHint {
                                            hint: quoted_string(name),
                                        }),
                                    )
                                })
                        } else if structure_loading {
                            menu.separator().menu_with_disabled(
                                "Loading indexes…",
                                Box::new(SetQueryHint {
                                    hint: String::new(),
                                }),
                                true,
                            )
                        } else {
                            menu
                        }
                    }
                }),
        )
        .child(
            div()
                .ml(px(layout::SPACE_SM))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child("MaxTimeMS"),
        )
        .child(compact_input(
            &bar.max_time_ms,
            Some(px(layout::chrome(72.0))),
            t,
            cx,
        ))
        .child(
            div()
                .ml(px(layout::SPACE_SM))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child("Skip"),
        )
        .child(compact_input(
            &bar.skip_input,
            Some(px(layout::chrome(64.0))),
            t,
            cx,
        ))
        .child(
            div()
                .ml(px(layout::SPACE_SM))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child("Limit"),
        )
        .child(compact_input(
            &bar.limit_input,
            Some(px(layout::chrome(64.0))),
            t,
            cx,
        ));

    // Row 5: Inspectable Generated Query Preview Strip + Action Buttons
    let preview_row = div()
        .w_full()
        .mt(px(layout::SPACE_XS))
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px(px(layout::SPACE_SM))
                .py(px(layout::SPACE_XS))
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.element_active)
                .border_1()
                .border_color(t.border)
                .overflow_hidden()
                .font_family(fonts(cx).editor.clone())
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text)
                .whitespace_nowrap()
                .text_ellipsis()
                .child(
                    StyledText::new(SharedString::from(preview_sql)).with_highlights(highlights),
                ),
        )
        .child(
            icon_label_button(
                "query-bar-reset",
                icon_path::RESET,
                "Reset",
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .tooltip("Clear filters, sort, projection, hint, collation, maxTimeMS, and skip")
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(ResetQueryOptions), cx);
            }),
        )
        .child(
            icon_button(
                "query-bar-copy",
                icon_path::COPY,
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .tooltip("Copy generated query")
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(CopyGeneratedQuery), cx);
            }),
        )
        .child(
            icon_label_button(
                "query-bar-open-tab",
                icon_path::SCRATCH_QUERY,
                "Open in Query Tab",
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .tooltip("Open this generated query in a new query tab")
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(OpenGeneratedQuery), cx);
            }),
        )
        .child(render_find_button("query-bar-find", t));

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_XS))
        .px(px(layout::SPACE_SM))
        .py(px(layout::SPACE_SM))
        .border_t_1()
        .border_color(t.border)
        .bg(t.panel_glass())
        .child(projection_row)
        .child(sort_row)
        .child(collation_row)
        .child(hint_and_limits_row)
        .child(preview_row)
        .into_any_element()
}

/// Compact single-line text field dressed to match the filter strip controls.
fn compact_input(
    input: &Entity<InputState>,
    width: Option<gpui::Pixels>,
    t: Theme,
    cx: &App,
) -> gpui::Div {
    div()
        .h(px(layout::chrome(layout::CONTROL_HEIGHT_COMPACT)))
        .when_some(width, |this, w| this.w(w).flex_shrink_0())
        .px(px(layout::SPACE_SM))
        .flex()
        .items_center()
        .rounded(px(layout::RADIUS_CONTROL))
        .bg(cx.theme().input_background())
        .border_1()
        .border_color(t.border_strong)
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text)
        .child(
            Input::new(input)
                .appearance(false)
                .px_0()
                .h_full()
                .text_size(px(layout::chrome(layout::TEXT_SM))),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Column, ColumnDefinition, Index, IndexKind, Structure};

    #[test]
    fn active_option_count_counts_projection_sort_hint_collation_and_max_time() {
        let empty = FindOptions::default();
        assert_eq!(active_option_count(&empty, &[]), 0);

        let one = FindOptions {
            projection: r#"{"name": 1}"#.into(),
            ..FindOptions::default()
        };
        assert_eq!(active_option_count(&one, &[]), 1);

        let all = FindOptions {
            projection: r#"{"name": 1}"#.into(),
            hint: r#""name_1""#.into(),
            collation: r#"{"locale": "en", "strength": 2}"#.into(),
            max_time_ms: Some(1000),
        };
        let sort = [SortKey::new(r#""createdAt""#, false)];
        assert_eq!(active_option_count(&all, &sort), 5);
    }

    #[test]
    fn toggle_projection_field_builds_toggles_and_clears_cleanly() {
        let s1 = toggle_projection_field("", "name");
        assert_eq!(s1, r#"{"name": 1}"#);
        let s2 = toggle_projection_field(&s1, "email");
        assert_eq!(s2, r#"{"name": 1, "email": 1}"#);
        let s3 = toggle_projection_field(&s2, "name");
        assert_eq!(s3, r#"{"email": 1}"#);
        let s4 = toggle_projection_field(&s3, "email");
        assert_eq!(s4, "");

        // Preserves exclusion mode when toggling fields.
        let excl = toggle_projection_mode(&s2);
        assert_eq!(excl, r#"{"name": 0, "email": 0}"#);
        let excl2 = toggle_projection_field(&excl, "secret");
        assert_eq!(excl2, r#"{"name": 0, "email": 0, "secret": 0}"#);

        // Handles mixed inclusion with `_id: 0`.
        let mixed = toggle_projection_field(r#"{"name": 1, "_id": 0}"#, "email");
        assert_eq!(mixed, r#"{"name": 1, "_id": 0, "email": 1}"#);
        let mixed_removed = toggle_projection_field(&mixed, "_id");
        assert_eq!(mixed_removed, r#"{"name": 1, "email": 1}"#);

        // Ignores operator-prefixed names.
        assert_eq!(toggle_projection_field(&s1, "$where"), s1);
    }

    #[test]
    fn parse_options_inputs_validates_all_fields_and_blocks_js_operators() {
        let (opts, skip, limit) = parse_options_inputs(
            r#"{"name": 1, "email": 1}"#,
            "email_1",
            r#"{"locale": "en", "strength": 2}"#,
            "5000",
            "20",
            "50",
        )
        .expect("valid inputs");
        assert_eq!(opts.projection, r#"{"name": 1, "email": 1}"#);
        assert_eq!(opts.hint, r#""email_1""#);
        assert_eq!(opts.collation, r#"{"locale": "en", "strength": 2}"#);
        assert_eq!(opts.max_time_ms, Some(5000));
        assert_eq!(skip, 20);
        assert_eq!(limit, Some(50));

        // Empty inputs yield default options, skip 0, no limit.
        let (empty, skip0, no_limit) =
            parse_options_inputs("", "", "", "", "", "").expect("empty valid");
        assert!(empty.is_empty());
        assert_eq!(skip0, 0);
        assert_eq!(no_limit, None);

        // Forbidden JavaScript operators are rejected with explicit notice.
        let err = parse_options_inputs("{$where: '1'}", "", "", "", "", "").unwrap_err();
        assert!(err.contains("JavaScript"), "{err}");
        let err = parse_options_inputs("", "{$where: '1'}", "", "", "", "").unwrap_err();
        assert!(err.contains("JavaScript"), "{err}");
        let err = parse_options_inputs("", "", "{locale: 'en', $accumulator: {}}", "", "", "")
            .unwrap_err();
        assert!(err.contains("JavaScript"), "{err}");

        // Invalid syntax and zero/negative bounds are rejected.
        assert!(parse_options_inputs("{bad", "", "", "", "", "").is_err());
        assert!(parse_options_inputs("", "{bad", "", "", "", "").is_err());
        assert!(parse_options_inputs("", "", "{bad", "", "", "").is_err());
        assert!(parse_options_inputs("", "", "", "0", "", "").is_err());
        assert!(parse_options_inputs("", "", "", "-5", "", "").is_err());
        assert!(parse_options_inputs("", "", "", "abc", "", "").is_err());
        assert!(parse_options_inputs("", "", "", "", "-1", "").is_err());
        assert!(parse_options_inputs("", "", "", "", "", "0").is_err());
        assert!(parse_options_inputs("", "", "", "", "", "abc").is_err());
    }

    #[test]
    fn available_fields_merges_structure_and_grid_columns_without_duplicates() {
        let structure = StructureState::Loaded(Structure {
            columns: vec![
                ColumnDefinition {
                    name: "_id".into(),
                    data_type: "objectId".into(),
                    nullable: false,
                    default: None,
                },
                ColumnDefinition {
                    name: "name".into(),
                    data_type: "string".into(),
                    nullable: true,
                    default: None,
                },
                ColumnDefinition {
                    name: "$bad".into(),
                    data_type: "string".into(),
                    nullable: true,
                    default: None,
                },
            ],
            ..Structure::default()
        });
        let grid_cols = vec![
            Column {
                name: "name".into(),
                data_type: None,
            },
            Column {
                name: "extra".into(),
                data_type: None,
            },
            Column {
                name: "nested.path".into(),
                data_type: None,
            },
        ];
        assert_eq!(
            available_fields(&structure, &grid_cols),
            vec!["_id", "name", "extra"]
        );
    }

    #[test]
    fn hint_matching_and_index_formatting_work_with_and_without_columns() {
        assert!(hint_matches_index(r#""email_1""#, "email_1"));
        assert!(!hint_matches_index(r#""_id_""#, "email_1"));
        assert!(!hint_matches_index(r#"{"email": 1}"#, "email_1"));

        let with_cols = Index {
            name: "email_1_createdAt_-1".into(),
            kind: IndexKind::Unique,
            columns: vec!["email".into(), "createdAt DESC".into()],
            predicate: None,
            definition: String::new(),
        };
        assert_eq!(
            format_index_label(&with_cols),
            "email_1_createdAt_-1 (email, createdAt DESC)"
        );

        let no_cols = Index {
            name: "_id_".into(),
            kind: IndexKind::Primary,
            columns: vec![],
            predicate: None,
            definition: String::new(),
        };
        assert_eq!(format_index_label(&no_cols), "_id_");
    }
}
