//! MongoDB Compass-style document presentation: Document tree view, JSON view,
//! long-text wrap/unwrap controls, and field coverage / type drift summary.
//!
//! Everything here reads only [`QueryResult`] (`columns`, `rows`, `cell_types`)
//! and never touches any driver or BSON crate directly (AGENTS.md hard rule 4).

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, ClipboardItem, Context, Div, ElementId, Entity, Focusable, FontWeight,
    HighlightStyle, InteractiveElement, IntoElement, ListAlignment, ListState, MouseButton,
    MouseDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText,
    Window, div, list, prelude::FluentBuilder, px,
};
use gpui_base::{SelectableText, TextSelection};
use gpui_component::{
    ActiveTheme, RopeExt,
    highlighter::{HighlightTheme, SyntaxHighlighter},
    input::Rope,
    scroll::Scrollbar,
    table::TableState,
};

use crate::{
    CopySelection, Workspace,
    db::{MISSING, QueryResult, ResultViewMode},
    icons::icon,
    result_grid::{FIELD_DISPLAY_LIMIT, ResultGrid},
    theme::{Theme, fonts, layout, theme},
    ui::{
        Control, Tone, button, choice_button, group_thousands, icon_button, icon_label_button,
        segmented, segmented_icon_choice,
    },
};

/// Strings longer than this (or containing line breaks) get an inline
/// Wrap / Unwrap control so wide prose fields never push the rest of a
/// document card off screen.
pub const LONG_TEXT_CHARS: usize = 100;

/// Maximum characters kept in a single-line preview of a long string.
pub const LONG_TEXT_PREVIEW_CHARS: usize = 100;

/// Maximum characters shaped for a single JSON card body before clipping so
/// multi-megabyte documents stay responsive; Copy JSON still copies all of it.
const JSON_CARD_DISPLAY_LIMIT: usize = 12_000;

/// Maximum nesting depth rendered recursively to protect against pathological
/// payloads.
const MAX_TREE_DEPTH: usize = 32;

/// Normalized BSON / JSON value kind for type badges, schema drift detection,
/// and semantic syntax colouring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BsonKind {
    ObjectId,
    String,
    Int32,
    Int64,
    Double,
    Decimal128,
    Bool,
    Date,
    Object,
    Array,
    Binary,
    Regex,
    Timestamp,
    JavaScript,
    Null,
    MinKey,
    MaxKey,
    Symbol,
    Undefined,
    DbPointer,
}

impl BsonKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ObjectId => "ObjectId",
            Self::String => "String",
            Self::Int32 => "Int32",
            Self::Int64 => "Int64",
            Self::Double => "Double",
            Self::Decimal128 => "Decimal128",
            Self::Bool => "Boolean",
            Self::Date => "Date",
            Self::Object => "Object",
            Self::Array => "Array",
            Self::Binary => "Binary",
            Self::Regex => "Regex",
            Self::Timestamp => "Timestamp",
            Self::JavaScript => "JavaScript",
            Self::Null => "Null",
            Self::MinKey => "MinKey",
            Self::MaxKey => "MaxKey",
            Self::Symbol => "Symbol",
            Self::Undefined => "Undefined",
            Self::DbPointer => "DBPointer",
        }
    }
}

/// A parsed value inside a reconstructed document tree.
#[derive(Clone, Debug, PartialEq)]
pub enum DocValue {
    Null,
    Bool(bool),
    Int32(String),
    Int64(String),
    Double(String),
    Decimal128(String),
    String(String),
    ObjectId(String),
    Date(String),
    Binary(String),
    Regex(String),
    Timestamp(String),
    JavaScript(String),
    Special { kind: BsonKind, display: String },
    Object(Vec<DocField>),
    Array(Vec<DocValue>),
}

impl DocValue {
    pub fn kind(&self) -> BsonKind {
        match self {
            Self::Null => BsonKind::Null,
            Self::Bool(_) => BsonKind::Bool,
            Self::Int32(_) => BsonKind::Int32,
            Self::Int64(_) => BsonKind::Int64,
            Self::Double(_) => BsonKind::Double,
            Self::Decimal128(_) => BsonKind::Decimal128,
            Self::String(_) => BsonKind::String,
            Self::ObjectId(_) => BsonKind::ObjectId,
            Self::Date(_) => BsonKind::Date,
            Self::Binary(_) => BsonKind::Binary,
            Self::Regex(_) => BsonKind::Regex,
            Self::Timestamp(_) => BsonKind::Timestamp,
            Self::JavaScript(_) => BsonKind::JavaScript,
            Self::Special { kind, .. } => *kind,
            Self::Object(_) => BsonKind::Object,
            Self::Array(_) => BsonKind::Array,
        }
    }

    /// Compact type pill text, including element counts for containers.
    pub fn type_badge(&self) -> String {
        match self {
            Self::Object(fields) => format!("Object{{{}}}", fields.len()),
            Self::Array(items) => format!("Array[{}]", items.len()),
            _ => self.kind().label().to_string(),
        }
    }

    /// The raw value put on the clipboard by a field's Copy Value button.
    pub fn copy_text(&self) -> String {
        match self {
            Self::Null => "null".to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Int32(s)
            | Self::Int64(s)
            | Self::Double(s)
            | Self::Decimal128(s)
            | Self::String(s)
            | Self::ObjectId(s)
            | Self::Date(s)
            | Self::Binary(s)
            | Self::Regex(s)
            | Self::Timestamp(s)
            | Self::JavaScript(s) => s.clone(),
            Self::Special { display, .. } => display.clone(),
            Self::Object(_) | Self::Array(_) => {
                let mut out = String::new();
                write_value_json(self, 0, &mut out);
                out
            }
        }
    }
}

/// One key/value entry inside a document or nested object.
#[derive(Clone, Debug, PartialEq)]
pub struct DocField {
    pub key: String,
    pub value: DocValue,
}

/// One reconstructed document corresponding to a row in [`QueryResult`].
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedDocument {
    pub row_index: usize,
    pub id_preview: Option<String>,
    pub fields: Vec<DocField>,
    pub json: String,
}

/// Coverage and observed types for one top-level field across the displayed
/// documents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldSummary {
    pub name: String,
    pub present_count: usize,
    pub total_docs: usize,
    pub presence_pct: u8,
    pub types: Vec<BsonKind>,
    /// True when the field carries more than one non-null BSON type across the
    /// displayed documents.
    pub has_drift: bool,
}

/// Cache key tying parsed documents to the exact snapshot of rows in
/// [`ResultGrid`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheKey {
    rows_id: u64,
    replaced_id: u64,
    row_count: usize,
    col_count: usize,
}

struct ParsedCache {
    key: CacheKey,
    /// Shared with the virtual list's item closure, which outlives the render.
    docs: Rc<Vec<ParsedDocument>>,
    schema: Vec<FieldSummary>,
}

/// Pixels rendered beyond the visible area, so scrolling does not pop cards in.
const LIST_OVERDRAW: f32 = 600.;

/// A card's height before it is first drawn, from its top-level field count,
/// so the scrollbar thumb is about the right size from the first frame. Each
/// estimate is replaced by the real height once the card is laid out.
const CARD_CHROME_HEIGHT: f32 = 48.;
const CARD_FIELD_HEIGHT: f32 = 22.;

/// Everything that decides the cards' heights. A change in the rows or the
/// mode resets the list; any other change keeps the scroll position and only
/// remeasures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayoutSignature {
    key: CacheKey,
    mode: ResultViewMode,
    show_types: bool,
    wrap_long_text: bool,
    default_nested_expanded: bool,
    generation: u64,
}

/// Per-tab interactive state for Document View and JSON View.
///
/// The parsed document tree is cached behind a `RefCell` so rendering (which
/// holds `&Profile`) populates or reuses it without re-parsing JSON on scroll
/// or redraws.
pub(crate) struct DocumentViewState {
    pub(crate) collapsed_docs: HashSet<usize>,
    /// Overrides against `default_nested_expanded` (XOR semantics).
    pub(crate) expanded_paths: HashSet<(usize, String)>,
    pub(crate) default_nested_expanded: bool,
    /// Global wrap setting for long text fields (default `false`: compact
    /// single-line previews with inline Wrap affordances).
    pub(crate) wrap_long_text: bool,
    /// Per-field wrap overrides (XOR against `wrap_long_text`).
    pub(crate) unwrapped_fields: HashSet<(usize, String)>,
    pub(crate) show_types: bool,
    pub(crate) show_schema_strip: bool,
    /// Row index whose document was just copied, cleared by a one-shot timer.
    pub(crate) copied_doc: Option<usize>,
    cache: RefCell<Option<ParsedCache>>,
    /// The virtual list of cards: only the visible ones are built and laid
    /// out, since a page holds up to a thousand documents.
    list: ListState,
    layout_signature: Cell<Option<LayoutSignature>>,
    /// Bumped by every toggle that can change a card's height.
    layout_generation: u64,
}

impl Default for DocumentViewState {
    fn default() -> Self {
        Self {
            collapsed_docs: HashSet::new(),
            expanded_paths: HashSet::new(),
            default_nested_expanded: false,
            wrap_long_text: false,
            unwrapped_fields: HashSet::new(),
            show_types: true,
            show_schema_strip: false,
            copied_doc: None,
            cache: RefCell::new(None),
            list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
            layout_signature: Cell::new(None),
            layout_generation: 0,
        }
    }
}

impl DocumentViewState {
    /// Effective wrap state for a single long-text field:
    /// `wrap_long_text ^ unwrapped_fields.contains(...)`.
    pub fn is_field_wrapped(&self, doc_index: usize, path: &str) -> bool {
        self.wrap_long_text
            ^ self
                .unwrapped_fields
                .contains(&(doc_index, path.to_string()))
    }

    pub fn toggle_field_wrap(&mut self, doc_index: usize, path: String) {
        self.layout_generation += 1;
        let key = (doc_index, path);
        if !self.unwrapped_fields.remove(&key) {
            self.unwrapped_fields.insert(key);
        }
    }

    pub fn toggle_global_wrap(&mut self) {
        self.layout_generation += 1;
        self.wrap_long_text = !self.wrap_long_text;
    }

    /// Effective expanded state for a nested object/array path.
    pub fn is_path_expanded(&self, doc_index: usize, path: &str) -> bool {
        self.default_nested_expanded ^ self.expanded_paths.contains(&(doc_index, path.to_string()))
    }

    pub fn toggle_path(&mut self, doc_index: usize, path: String) {
        self.layout_generation += 1;
        let key = (doc_index, path);
        if !self.expanded_paths.remove(&key) {
            self.expanded_paths.insert(key);
        }
    }

    pub fn toggle_doc_collapsed(&mut self, doc_index: usize) {
        self.layout_generation += 1;
        if !self.collapsed_docs.remove(&doc_index) {
            self.collapsed_docs.insert(doc_index);
        }
    }

    pub fn expand_all(&mut self) {
        self.layout_generation += 1;
        self.collapsed_docs.clear();
        self.expanded_paths.clear();
        self.default_nested_expanded = true;
    }

    /// Collapses all expanded nested trees first; if every nested tree is
    /// already collapsed, collapses all document cards.
    pub fn collapse_all(&mut self, doc_count: usize) {
        self.layout_generation += 1;
        if self.default_nested_expanded || !self.expanded_paths.is_empty() {
            self.default_nested_expanded = false;
            self.expanded_paths.clear();
        } else {
            self.collapsed_docs.extend(0..doc_count);
        }
    }

    fn ensure_cache(&self, delegate: &ResultGrid) {
        let result = delegate.result();
        let key = CacheKey {
            rows_id: delegate.rows_id(),
            replaced_id: delegate.replaced_id(),
            row_count: result.rows.len(),
            col_count: result.columns.len(),
        };
        let needs_rebuild = self
            .cache
            .borrow()
            .as_ref()
            .is_none_or(|cached| cached.key != key);
        if needs_rebuild {
            let started = Instant::now();
            let docs = parse_documents(result);
            let parsed = started.elapsed();
            let schema = summarize_fields(&docs);
            tracing::debug!(
                rows = key.row_count,
                columns = key.col_count,
                rows_id = key.rows_id,
                replaced_id = key.replaced_id,
                parse_ms = parsed.as_secs_f64() * 1e3,
                schema_ms = (started.elapsed() - parsed).as_secs_f64() * 1e3,
                "document view: cache rebuilt"
            );
            *self.cache.borrow_mut() = Some(ParsedCache {
                key,
                docs: Rc::new(docs),
                schema,
            });
        }
    }

    /// The list state, reset when the rows or the mode changed and remeasured
    /// when only a card's height may have (a toggle, Types, wrap).
    fn sync_list(&self, key: CacheKey, mode: ResultViewMode, docs: &[ParsedDocument]) -> ListState {
        let signature = LayoutSignature {
            key,
            mode,
            show_types: self.show_types,
            wrap_long_text: self.wrap_long_text,
            default_nested_expanded: self.default_nested_expanded,
            generation: self.layout_generation,
        };
        match self.layout_signature.replace(Some(signature)) {
            Some(previous) if previous == signature => {}
            Some(previous) if previous.key == key && previous.mode == mode => {
                self.list.remeasure();
            }
            _ => {
                let fields: usize = docs.iter().map(|doc| doc.fields.len()).sum();
                let average = fields as f32 / docs.len().max(1) as f32;
                let hint = CARD_CHROME_HEIGHT + CARD_FIELD_HEIGHT * average;
                self.list.reset_with_uniform_height(docs.len(), px(hint));
            }
        }
        self.list.clone()
    }

    /// The toggles a card reads, for the list's item closure, which runs after
    /// this render returns and so cannot borrow the tab.
    fn card_snapshot(&self) -> Self {
        Self {
            collapsed_docs: self.collapsed_docs.clone(),
            expanded_paths: self.expanded_paths.clone(),
            default_nested_expanded: self.default_nested_expanded,
            wrap_long_text: self.wrap_long_text,
            unwrapped_fields: self.unwrapped_fields.clone(),
            show_types: self.show_types,
            show_schema_strip: self.show_schema_strip,
            copied_doc: self.copied_doc,
            cache: RefCell::new(None),
            list: self.list.clone(),
            layout_signature: Cell::new(None),
            layout_generation: self.layout_generation,
        }
    }

    /// Returns the pretty-printed JSON of `row_index` from the cache (or
    /// reconstructs it on demand).
    pub(crate) fn json_for_row(&self, delegate: &ResultGrid, row_index: usize) -> Option<String> {
        self.ensure_cache(delegate);
        self.cache
            .borrow()
            .as_ref()?
            .docs
            .get(row_index)
            .map(|doc| doc.json.clone())
    }
}

/// Whether `text` warrants inline Wrap / Unwrap controls.
pub fn is_long_text(text: &str) -> bool {
    text.contains('\n') || text.contains('\r') || text.chars().count() > LONG_TEXT_CHARS
}

/// Collapses line breaks and truncates `text` to at most `max_chars`
/// characters with a trailing `…`, always on a UTF-8 character boundary.
pub fn single_line_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_chars * 4 + 4));
    let mut count = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if count >= max_chars {
            out.push('…');
            return out;
        }
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('↵');
                count += 1;
            }
            '\n' => {
                out.push('↵');
                count += 1;
            }
            '\t' => {
                out.push(' ');
                count += 1;
            }
            other => {
                out.push(other);
                count += 1;
            }
        }
    }
    out
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, returning
/// `(slice, was_truncated)`.
pub fn truncate_display_text(text: &str, max_chars: usize) -> (Cow<'_, str>, bool) {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (Cow::Borrowed(&text[..byte_idx]), true),
        None => (Cow::Borrowed(text), false),
    }
}

/// Reconstructs every row of `result` into a [`ParsedDocument`].
///
/// Fields tagged [`MISSING`] are omitted (sparse documents only carry fields
/// they contain), `_id` is placed first when present, and `object`/`array`
/// JSON cells are parsed recursively with Extended JSON BSON wrapper
/// recognition.
pub fn parse_documents(result: &QueryResult) -> Vec<ParsedDocument> {
    // Column ordering: `_id` first if present, then the remaining columns in
    // the order returned by the server.
    let mut col_order: Vec<usize> = (0..result.columns.len()).collect();
    col_order.sort_by_key(|&idx| result.columns[idx].name != "_id");

    result
        .rows
        .iter()
        .enumerate()
        .map(|(row_index, row)| {
            let row_types = result.cell_types.get(row_index);
            let mut fields = Vec::with_capacity(col_order.len());
            let mut id_preview = None;

            for &col_ix in &col_order {
                let col_name = &result.columns[col_ix].name;
                let cell = row.get(col_ix);
                let cell_type = row_types.and_then(|types| types.get(col_ix).copied());

                let Some(value) = parse_top_level_cell(cell, cell_type) else {
                    continue;
                };
                if col_name == "_id" && id_preview.is_none() {
                    id_preview = Some(compact_id_preview(&value));
                }
                fields.push(DocField {
                    key: col_name.clone(),
                    value,
                });
            }

            let mut doc = ParsedDocument {
                row_index,
                id_preview,
                fields,
                json: String::new(),
            };
            doc.json = document_to_json(&doc);
            doc
        })
        .collect()
}

fn compact_id_preview(value: &DocValue) -> String {
    let raw = match value {
        DocValue::ObjectId(hex) => hex.clone(),
        DocValue::String(s) => s.clone(),
        other => other.copy_text(),
    };
    single_line_preview(&raw, 28)
}

/// Parses one top-level cell from `QueryResult` using its `cell_type` tag.
/// Returns `None` when `cell_type` is [`MISSING`].
pub fn parse_top_level_cell(cell: Option<&str>, cell_type: Option<&str>) -> Option<DocValue> {
    if cell_type == Some(MISSING) {
        return None;
    }
    let Some(text) = cell else {
        return Some(match cell_type {
            Some("undefined") => DocValue::Special {
                kind: BsonKind::Undefined,
                display: "undefined".to_string(),
            },
            _ => DocValue::Null,
        });
    };

    Some(match cell_type {
        Some("objectId") => DocValue::ObjectId(text.to_string()),
        Some("string") => DocValue::String(text.to_string()),
        Some("int") => DocValue::Int32(text.to_string()),
        Some("long") => DocValue::Int64(text.to_string()),
        Some("double") => DocValue::Double(text.to_string()),
        Some("decimal") => DocValue::Decimal128(text.to_string()),
        Some("bool") => DocValue::Bool(text == "true"),
        Some("date") => DocValue::Date(text.to_string()),
        Some("binData") => DocValue::Binary(text.to_string()),
        Some("regex") => DocValue::Regex(text.to_string()),
        Some("timestamp") => DocValue::Timestamp(text.to_string()),
        Some("javascript") => DocValue::JavaScript(text.to_string()),
        Some("minKey") => DocValue::Special {
            kind: BsonKind::MinKey,
            display: text.to_string(),
        },
        Some("maxKey") => DocValue::Special {
            kind: BsonKind::MaxKey,
            display: text.to_string(),
        },
        Some("null") => DocValue::Null,
        Some("object" | "array" | "javascriptWithScope" | "symbol" | "dbPointer" | "undefined") => {
            match serde_json::from_str::<serde_json::Value>(text) {
                Ok(parsed) => parse_json_value(&parsed),
                Err(_) => DocValue::String(text.to_string()),
            }
        }
        _ => {
            let trimmed = text.trim();
            if (trimmed.starts_with('{') && trimmed.ends_with('}'))
                || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            {
                match serde_json::from_str::<serde_json::Value>(trimmed) {
                    Ok(parsed) => parse_json_value(&parsed),
                    Err(_) => DocValue::String(text.to_string()),
                }
            } else {
                DocValue::String(text.to_string())
            }
        }
    })
}

/// Converts a `serde_json::Value` into a [`DocValue`], recognizing MongoDB
/// Extended JSON wrappers (`$oid`, `$date`, `$numberLong`, `$numberDecimal`,
/// `$numberDouble`, `$numberInt`, `$binary`, `$regularExpression`,
/// `$timestamp`, `$code`, `$minKey`, `$maxKey`, `$symbol`, `$undefined`).
pub fn parse_json_value(value: &serde_json::Value) -> DocValue {
    match value {
        serde_json::Value::Null => DocValue::Null,
        serde_json::Value::Bool(b) => DocValue::Bool(*b),
        serde_json::Value::String(s) => DocValue::String(s.clone()),
        serde_json::Value::Number(n) => {
            let raw = n.to_string();
            if raw.contains('.') || raw.contains('e') || raw.contains('E') {
                DocValue::Double(raw)
            } else if n.as_i64().is_some_and(|v| i32::try_from(v).is_ok()) {
                DocValue::Int32(raw)
            } else {
                DocValue::Int64(raw)
            }
        }
        serde_json::Value::Array(items) => {
            DocValue::Array(items.iter().map(parse_json_value).collect())
        }
        serde_json::Value::Object(map) => {
            if let Some(ext) = parse_extended_json_object(map) {
                return ext;
            }
            let fields = map
                .iter()
                .map(|(k, v)| DocField {
                    key: k.clone(),
                    value: parse_json_value(v),
                })
                .collect();
            DocValue::Object(fields)
        }
    }
}

fn parse_extended_json_object(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Option<DocValue> {
    if map.len() == 1 {
        let (key, val) = map.iter().next()?;
        return match key.as_str() {
            "$oid" => val.as_str().map(|s| DocValue::ObjectId(s.to_string())),
            "$date" => match val {
                serde_json::Value::String(iso) => Some(DocValue::Date(iso.clone())),
                serde_json::Value::Object(inner) if inner.len() == 1 => inner
                    .get("$numberLong")
                    .and_then(|v| v.as_str())
                    .map(|ms| DocValue::Date(format!("Date({ms}ms)"))),
                serde_json::Value::Number(ms) => Some(DocValue::Date(format!("Date({ms}ms)"))),
                _ => None,
            },
            "$numberInt" => val.as_str().map(|s| DocValue::Int32(s.to_string())),
            "$numberLong" => val.as_str().map(|s| DocValue::Int64(s.to_string())),
            "$numberDouble" => val.as_str().map(|s| DocValue::Double(s.to_string())),
            "$numberDecimal" => val.as_str().map(|s| DocValue::Decimal128(s.to_string())),
            "$binary" => {
                let obj = val.as_object()?;
                let b64 = obj.get("base64")?.as_str()?;
                let sub = obj.get("subType").and_then(|v| v.as_str()).unwrap_or("00");
                Some(DocValue::Binary(format!("BinData(0x{sub}, '{b64}')")))
            }
            "$regularExpression" => {
                let obj = val.as_object()?;
                let pattern = obj.get("pattern")?.as_str()?;
                let options = obj.get("options").and_then(|v| v.as_str()).unwrap_or("");
                Some(DocValue::Regex(format!("/{pattern}/{options}")))
            }
            "$timestamp" => {
                let obj = val.as_object()?;
                let t = obj.get("t")?.as_u64()?;
                let i = obj.get("i")?.as_u64()?;
                Some(DocValue::Timestamp(format!(
                    "Timestamp({{ t: {t}, i: {i} }})"
                )))
            }
            "$code" => val.as_str().map(|s| DocValue::JavaScript(s.to_string())),
            "$minKey" => Some(DocValue::Special {
                kind: BsonKind::MinKey,
                display: "MinKey()".to_string(),
            }),
            "$maxKey" => Some(DocValue::Special {
                kind: BsonKind::MaxKey,
                display: "MaxKey()".to_string(),
            }),
            "$symbol" => val.as_str().map(|s| DocValue::Special {
                kind: BsonKind::Symbol,
                display: s.to_string(),
            }),
            "$undefined" if val == &serde_json::Value::Bool(true) => Some(DocValue::Special {
                kind: BsonKind::Undefined,
                display: "undefined".to_string(),
            }),
            "$dbPointer" => Some(DocValue::Special {
                kind: BsonKind::DbPointer,
                display: val.to_string(),
            }),
            _ => None,
        };
    }

    if map.len() == 2
        && let (Some(code), Some(_scope)) = (
            map.get("$code").and_then(|v| v.as_str()),
            map.get("$scope").and_then(|v| v.as_object()),
        )
    {
        return Some(DocValue::JavaScript(code.to_string()));
    }
    None
}

/// Formats a [`ParsedDocument`] as clean, valid, pretty-printed JSON while
/// preserving `_id`-first field ordering.
pub fn document_to_json(doc: &ParsedDocument) -> String {
    fields_to_json(&doc.fields)
}

fn fields_to_json(fields: &[DocField]) -> String {
    let mut out = String::new();
    write_object_json(fields, 0, &mut out);
    out
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_object_json(fields: &[DocField], depth: usize, out: &mut String) {
    if fields.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push_str("{\n");
    for (idx, field) in fields.iter().enumerate() {
        push_indent(out, depth + 1);
        write_escaped_json_string(&field.key, out);
        out.push_str(": ");
        write_value_json(&field.value, depth + 1, out);
        if idx + 1 < fields.len() {
            out.push(',');
        }
        out.push('\n');
    }
    push_indent(out, depth);
    out.push('}');
}

fn write_value_json(value: &DocValue, depth: usize, out: &mut String) {
    match value {
        DocValue::Null => out.push_str("null"),
        DocValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        DocValue::Int32(s) | DocValue::Int64(s) => {
            if s.parse::<i64>().is_ok() || s.parse::<u64>().is_ok() {
                out.push_str(s);
            } else {
                write_escaped_json_string(s, out);
            }
        }
        DocValue::Double(s) => {
            if s.parse::<f64>().is_ok_and(|f| f.is_finite()) {
                out.push_str(s);
            } else {
                out.push_str(r#"{"$numberDouble": "#);
                write_escaped_json_string(s, out);
                out.push('}');
            }
        }
        DocValue::Decimal128(s) => {
            out.push_str(r#"{"$numberDecimal": "#);
            write_escaped_json_string(s, out);
            out.push('}');
        }
        DocValue::String(s) => write_escaped_json_string(s, out),
        DocValue::ObjectId(hex) => {
            out.push_str(r#"{"$oid": "#);
            write_escaped_json_string(hex, out);
            out.push('}');
        }
        DocValue::Date(iso) => {
            out.push_str(r#"{"$date": "#);
            write_escaped_json_string(iso, out);
            out.push('}');
        }
        DocValue::Binary(s)
        | DocValue::Regex(s)
        | DocValue::Timestamp(s)
        | DocValue::JavaScript(s) => write_escaped_json_string(s, out),
        DocValue::Special { display, .. } => write_escaped_json_string(display, out),
        DocValue::Object(fields) => write_object_json(fields, depth, out),
        DocValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (idx, item) in items.iter().enumerate() {
                push_indent(out, depth + 1);
                write_value_json(item, depth + 1, out);
                if idx + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(out, depth);
            out.push(']');
        }
    }
}

fn write_escaped_json_string(text: &str, out: &mut String) {
    match serde_json::to_string(text) {
        Ok(encoded) => out.push_str(&encoded),
        Err(_) => {
            out.push('"');
            out.push('"');
        }
    }
}

/// Computes field presence coverage and BSON type drift across `docs`.
pub fn summarize_fields(docs: &[ParsedDocument]) -> Vec<FieldSummary> {
    let total_docs = docs.len();
    if total_docs == 0 {
        return Vec::new();
    }

    let mut order: Vec<String> = Vec::new();
    let mut stats: HashMap<String, (usize, Vec<BsonKind>)> = HashMap::new();

    for doc in docs {
        for field in &doc.fields {
            let entry = stats.entry(field.key.clone()).or_insert_with(|| {
                order.push(field.key.clone());
                (0, Vec::new())
            });
            entry.0 += 1;
            let kind = field.value.kind();
            if !entry.1.contains(&kind) {
                entry.1.push(kind);
            }
        }
    }

    order.sort_by_key(|name| name != "_id");

    order
        .into_iter()
        .filter_map(|name| {
            let (present_count, mut types) = stats.remove(&name)?;
            // Place Null last so nullable fields read as `String | Null`.
            types.sort_by_key(|kind| *kind == BsonKind::Null);
            let non_null_types = types.iter().filter(|kind| **kind != BsonKind::Null).count();
            let presence_pct = ((present_count * 100 + total_docs / 2) / total_docs) as u8;
            Some(FieldSummary {
                name,
                present_count,
                total_docs,
                presence_pct,
                types,
                has_drift: non_null_types > 1,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// GPUI rendering
// ---------------------------------------------------------------------------

/// Toolbar rendered above MongoDB results when rows are present:
/// - Left: Documents | JSON | Table segmented switcher
/// - Right (in Document / JSON views): Wrap/Unwrap, Expand All, Collapse All,
///   Types, Schema toggles.
pub(crate) fn render_view_toolbar(
    mode: ResultViewMode,
    doc_view: &DocumentViewState,
    doc_count: usize,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let in_doc = mode == ResultViewMode::Document;
    let in_doc_or_json = matches!(mode, ResultViewMode::Document | ResultViewMode::Json);

    let switcher = segmented(t)
        .child(
            segmented_icon_choice(
                "result-view-documents",
                icon::LIST_TREE,
                "Documents",
                mode == ResultViewMode::Document,
                true,
                t,
            )
            .on_click(cx.listener(|workspace, _, _, cx| {
                workspace.set_result_view_mode(ResultViewMode::Document, cx);
            })),
        )
        .child(
            segmented_icon_choice(
                "result-view-json",
                icon::BRACES,
                "JSON",
                mode == ResultViewMode::Json,
                true,
                t,
            )
            .on_click(cx.listener(|workspace, _, _, cx| {
                workspace.set_result_view_mode(ResultViewMode::Json, cx);
            })),
        )
        .child(
            segmented_icon_choice(
                "result-view-table",
                icon::TABLE,
                "Table",
                mode == ResultViewMode::Table,
                true,
                t,
            )
            .on_click(cx.listener(|workspace, _, _, cx| {
                workspace.set_result_view_mode(ResultViewMode::Table, cx);
            })),
        );

    let wrap_label = if doc_view.wrap_long_text {
        "Unwrap"
    } else {
        "Wrap"
    };
    let wrap_tone = if doc_view.wrap_long_text {
        Tone::Primary
    } else {
        Tone::Quiet
    };

    div()
        .w_full()
        .h(px(layout::chrome(layout::TAB_HEIGHT)))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .px(px(layout::SPACE_SM))
        .border_b_1()
        .border_color(t.border)
        .child(switcher)
        .child(div().flex_1())
        .when(in_doc_or_json, |row| {
            row.child(
                icon_label_button(
                    "doc-toggle-wrap",
                    icon::WRAP_TEXT,
                    wrap_label,
                    wrap_tone,
                    Control::Compact,
                    t,
                )
                .tooltip("Wrap or unwrap long text fields")
                .on_click(cx.listener(|workspace, _, _, cx| {
                    workspace.toggle_doc_wrap(cx);
                })),
            )
        })
        .when(in_doc, |row| {
            row.child(
                icon_button(
                    "doc-expand-all",
                    icon::EXPAND_ALL,
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .tooltip("Expand all documents and nested fields")
                .on_click(cx.listener(|workspace, _, _, cx| {
                    workspace.expand_all_docs(cx);
                })),
            )
            .child(
                icon_button(
                    "doc-collapse-all",
                    icon::COLLAPSE_ALL,
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .tooltip("Collapse nested fields or documents")
                .on_click(cx.listener(move |workspace, _, _, cx| {
                    workspace.collapse_all_docs(doc_count, cx);
                })),
            )
            .child(
                choice_button("doc-toggle-types", "Types", doc_view.show_types, t, cx)
                    .tooltip("Show or hide BSON type badges")
                    .on_click(cx.listener(|workspace, _, _, cx| {
                        workspace.toggle_doc_types(cx);
                    })),
            )
            .child(
                choice_button(
                    "doc-toggle-schema",
                    "Schema",
                    doc_view.show_schema_strip,
                    t,
                    cx,
                )
                .tooltip("Show or hide field coverage and type drift summary")
                .on_click(cx.listener(|workspace, _, _, cx| {
                    workspace.toggle_doc_schema_strip(cx);
                })),
            )
        })
        .into_any_element()
}

/// Renders either the Compass-style Document tree view or the JSON card view.
///
/// Tracks `results.focus_handle(cx)` under `DataTable` key context so global
/// shortcuts (`secondary-w`, `secondary-k r`, `escape`, row delete/copy) behave
/// identically to Table View.
pub(crate) fn render_document_results(
    mode: ResultViewMode,
    results: &Entity<TableState<ResultGrid>>,
    doc_view: &DocumentViewState,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let grid_font = fonts(cx).grid.clone();
    let highlight_theme = cx.theme().highlight_theme.clone();
    let focus_handle = results.focus_handle(cx);
    let render_started = Instant::now();

    let (selected_row, row_meta): (Option<usize>, Vec<(bool, bool, bool)>) = {
        let table = results.read(cx);
        let delegate = table.delegate();
        doc_view.ensure_cache(delegate);
        let len = delegate.result().rows.len();
        let meta = (0..len)
            .map(|row| {
                (
                    delegate.row_editable(row),
                    delegate.has_pending_edits_on_row(row),
                    delegate.is_row_marked(row),
                )
            })
            .collect();
        (delegate.selected_row(), meta)
    };
    let prepared = render_started.elapsed();

    let cache_borrow = doc_view.cache.borrow();
    let Some(cached) = cache_borrow.as_ref() else {
        return div()
            .size_full()
            .track_focus(&focus_handle)
            .into_any_element();
    };

    let schema_strip = (mode == ResultViewMode::Document
        && doc_view.show_schema_strip
        && !cached.schema.is_empty())
    .then(|| render_schema_strip(&cached.schema, cached.docs.len(), t));

    let docs = Rc::clone(&cached.docs);
    let key = cached.key;
    drop(cache_borrow);
    let doc_count = docs.len();
    let json_bytes: usize = match mode {
        ResultViewMode::Json => docs.iter().map(|doc| doc.json.len()).sum(),
        _ => 0,
    };

    let list_state = doc_view.sync_list(key, mode, &docs);
    let view = Rc::new(doc_view.card_snapshot());
    let row_meta = Rc::new(row_meta);
    // Only the cards in (or near) the viewport reach this, during layout.
    let render_card = cx.processor(
        move |_: &mut Workspace, ix: usize, _, cx: &mut Context<Workspace>| {
            let Some(doc) = docs.get(ix) else {
                return div().into_any_element();
            };
            let (editable, edited, marked) = row_meta
                .get(doc.row_index)
                .copied()
                .unwrap_or((false, false, false));
            let selected = selected_row == Some(doc.row_index);
            let card = match mode {
                ResultViewMode::Json => render_json_card(
                    doc,
                    selected,
                    editable,
                    edited,
                    marked,
                    &view,
                    &grid_font,
                    &highlight_theme,
                    t,
                    cx,
                ),
                _ => render_document_card(
                    doc, selected, editable, edited, marked, &view, &grid_font, t, cx,
                ),
            };
            // The list has no gap or padding of its own.
            div()
                .w_full()
                .px(px(layout::SPACE_MD))
                .pb(px(layout::SPACE_SM))
                .when(ix == 0, |item| item.pt(px(layout::SPACE_MD)))
                .child(card)
                .into_any_element()
        },
    );
    log_slow_render(
        mode,
        doc_count,
        json_bytes,
        prepared,
        render_started.elapsed(),
    );

    div()
        .key_context("DataTable")
        .track_focus(&focus_handle)
        .size_full()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .on_action(cx.listener(copy_selected_text))
        .on_action(cx.listener(Workspace::delete_row))
        .on_action(cx.listener(Workspace::copy_row))
        .on_action(cx.listener(Workspace::copy_rows))
        .on_action(cx.listener(Workspace::copy_results))
        .children(schema_strip)
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(list(list_state.clone(), render_card).size_full())
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .child(Scrollbar::vertical(&list_state).id("document-results-scrollbar")),
                ),
        )
        .into_any_element()
}

/// A render this slow (or slower) is logged, so a hang on a big collection
/// shows which stage it spends its time in without logging every frame.
const SLOW_RENDER: Duration = Duration::from_millis(4);

fn log_slow_render(
    mode: ResultViewMode,
    docs: usize,
    json_bytes: usize,
    prepared: Duration,
    total: Duration,
) {
    if total < SLOW_RENDER {
        return;
    }
    tracing::debug!(
        ?mode,
        docs,
        json_bytes,
        prepare_ms = prepared.as_secs_f64() * 1e3,
        cards_ms = (total - prepared).as_secs_f64() * 1e3,
        total_ms = total.as_secs_f64() * 1e3,
        "document view: slow render"
    );
}

fn render_schema_strip(summaries: &[FieldSummary], doc_count: usize, t: Theme) -> AnyElement {
    let drift_count = summaries.iter().filter(|s| s.has_drift).count();
    let doc_noun = if doc_count == 1 { "doc" } else { "docs" };
    let field_noun = if summaries.len() == 1 {
        "field"
    } else {
        "fields"
    };

    div()
        .w_full()
        .flex_shrink_0()
        .px(px(layout::SPACE_MD))
        .py(px(layout::SPACE_SM))
        .border_b_1()
        .border_color(t.border)
        .bg(t.panel_glass())
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_XS))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text_muted)
                        .child(format!(
                            "Schema · {} {doc_noun} · {} {field_noun}",
                            group_thousands(doc_count as u64),
                            group_thousands(summaries.len() as u64),
                        )),
                )
                .when(drift_count > 0, |row| {
                    let noun = if drift_count == 1 { "field" } else { "fields" };
                    row.child(
                        div()
                            .px(px(layout::SPACE_XS))
                            .rounded(px(layout::RADIUS_CONTROL))
                            .bg(t.danger.over(t.bg, 0.16))
                            .text_color(t.danger)
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("{drift_count} {noun} with type drift")),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(layout::SPACE_XS))
                .children(summaries.iter().map(|summary| {
                    let types_text = summary
                        .types
                        .iter()
                        .map(|k| k.label())
                        .collect::<Vec<_>>()
                        .join(" | ");
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_XS))
                        .px(px(layout::SPACE_SM))
                        .py(px(2.))
                        .rounded(px(layout::RADIUS_CONTROL))
                        .border_1()
                        .border_color(if summary.has_drift {
                            t.danger.over(t.bg, 0.50).opaque()
                        } else {
                            t.border
                        })
                        .bg(if summary.has_drift {
                            t.danger.over(t.bg, 0.10).opaque()
                        } else {
                            t.element_hover
                        })
                        .text_size(px(layout::chrome(layout::TEXT_XS)))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if summary.name == "_id" {
                                    t.accent
                                } else {
                                    t.text
                                })
                                .child(summary.name.clone()),
                        )
                        .child(
                            div()
                                .text_color(t.text_faint)
                                .child(format!("{}%", summary.presence_pct)),
                        )
                        .child(
                            div()
                                .text_color(if summary.has_drift {
                                    t.danger
                                } else {
                                    t.text_muted
                                })
                                .child(types_text),
                        )
                })),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_document_card(
    doc: &ParsedDocument,
    selected: bool,
    editable: bool,
    edited: bool,
    marked: bool,
    doc_view: &DocumentViewState,
    grid_font: &SharedString,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let row = doc.row_index;
    let collapsed = doc_view.collapsed_docs.contains(&row);
    let copied = doc_view.copied_doc == Some(row);
    let group: SharedString = format!("doc-card-{row}").into();

    let card_header = render_card_header(
        doc, collapsed, true, editable, edited, marked, copied, &group, t, cx,
    );

    let card_body = (!collapsed).then(|| {
        div()
            .w_full()
            .px(px(layout::SPACE_MD))
            .py(px(layout::SPACE_SM))
            .flex()
            .flex_col()
            .gap(px(2.))
            .font_family(grid_font.clone())
            .text_size(px(layout::grid(layout::TEXT_SM)))
            .when(doc.fields.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(t.text_faint)
                        .italic()
                        .child("(empty document)"),
                )
            })
            .children(doc.fields.iter().map(|field| {
                render_doc_field(
                    row,
                    &field.key,
                    &field.value,
                    &field.key,
                    0,
                    doc_view,
                    t,
                    cx,
                )
            }))
    });

    card_shell(row, selected, edited, marked, group, t, cx)
        .child(card_header)
        .children(card_body)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_json_card(
    doc: &ParsedDocument,
    selected: bool,
    editable: bool,
    edited: bool,
    marked: bool,
    doc_view: &DocumentViewState,
    grid_font: &SharedString,
    highlight_theme: &HighlightTheme,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let row = doc.row_index;
    let collapsed = doc_view.collapsed_docs.contains(&row);
    let copied = doc_view.copied_doc == Some(row);
    let group: SharedString = format!("json-card-{row}").into();

    let card_header = render_card_header(
        doc, collapsed, true, editable, edited, marked, copied, &group, t, cx,
    );

    let card_body = (!collapsed).then(|| {
        let (shown, truncated) = truncate_display_text(&doc.json, JSON_CARD_DISPLAY_LIMIT);
        let lines = highlighted_json_lines(&shown, highlight_theme);
        let wrap = doc_view.wrap_long_text;
        let line_elements = lines.into_iter().map(|styled| {
            div()
                .min_w_0()
                .when(!wrap, |line| line.whitespace_nowrap())
                .text_color(t.text)
                .child(styled)
        });

        div()
            .id(("json-body", row))
            .w_full()
            .px(px(layout::SPACE_MD))
            .py(px(layout::SPACE_SM))
            .when(!wrap, |body| body.overflow_x_scroll())
            .flex()
            .flex_col()
            .font_family(grid_font.clone())
            .text_size(px(layout::grid(layout::TEXT_SM)))
            .children(line_elements)
            .when(truncated, |body| {
                body.child(
                    div()
                        .pt(px(layout::SPACE_XS))
                        .text_size(px(layout::chrome(layout::TEXT_XS)))
                        .text_color(t.text_faint)
                        .italic()
                        .child("… truncated for display — use Copy JSON for the complete document"),
                )
            })
    });

    card_shell(row, selected, edited, marked, group, t, cx)
        .child(card_header)
        .children(card_body)
        .into_any_element()
}

fn card_shell(
    row: usize,
    selected: bool,
    edited: bool,
    marked: bool,
    group: SharedString,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> Div {
    let border_color = if marked {
        t.danger.over(t.bg, 0.70).opaque()
    } else if selected {
        t.accent.opaque()
    } else {
        t.border
    };
    let bg_color = if marked {
        t.deleted
    } else if edited {
        t.updated
    } else {
        t.panel_glass()
    };

    div()
        .group(group)
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .rounded(px(layout::RADIUS_CONTROL))
        .border_1()
        .border_color(border_color)
        .bg(bg_color)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |workspace, _: &MouseDownEvent, window, cx| {
                workspace.select_doc_row(row, window, cx);
            }),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_card_header(
    doc: &ParsedDocument,
    collapsed: bool,
    collapsible: bool,
    editable: bool,
    edited: bool,
    marked: bool,
    copied: bool,
    group: &SharedString,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let row = doc.row_index;
    let field_count = doc.fields.len();
    let field_label = if field_count == 1 {
        "1 field".to_string()
    } else {
        format!("{field_count} fields")
    };

    let copy_btn: AnyElement = if copied {
        div()
            .size(px(Control::Inline.height()))
            .flex()
            .items_center()
            .justify_center()
            .child(
                icon(icon::CHECK)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(t.success),
            )
            .into_any_element()
    } else {
        icon_button(
            ("doc-copy-json", row),
            icon::COPY,
            Tone::Quiet,
            Control::Inline,
            t,
        )
        .tooltip("Copy document as JSON")
        .on_click(cx.listener(move |workspace, _, _, cx| {
            workspace.copy_doc_json(row, cx);
        }))
        .into_any_element()
    };

    let inspect_btn = icon_button(
        ("doc-inspect", row),
        icon::EDIT,
        Tone::Quiet,
        Control::Inline,
        t,
    )
    .tooltip("Inspect or edit in row panel")
    .on_click(cx.listener(move |workspace, _, window, cx| {
        workspace.inspect_doc_row(row, window, cx);
    }));

    let delete_btn = editable.then(|| {
        icon_button(
            ("doc-delete", row),
            icon::DELETE,
            Tone::Quiet,
            Control::Inline,
            t,
        )
        .tooltip("Delete document")
        .on_click(cx.listener(move |workspace, _, window, cx| {
            workspace.delete_doc_row(row, window, cx);
        }))
    });

    div()
        .w_full()
        .h(px(layout::chrome(layout::CONTROL_HEIGHT_COMPACT + 4.)))
        .px(px(layout::SPACE_SM))
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .when(!collapsed, |header| {
            header.border_b_1().border_color(t.border)
        })
        .when(collapsible, |header| {
            header.child(
                icon_button(
                    ("doc-collapse", row),
                    if collapsed {
                        icon::CHEVRON_RIGHT
                    } else {
                        icon::CHEVRON_DOWN
                    },
                    Tone::Quiet,
                    Control::Inline,
                    t,
                )
                .tooltip(if collapsed {
                    "Expand document"
                } else {
                    "Collapse document"
                })
                .on_click(cx.listener(move |workspace, _, _, cx| {
                    workspace.toggle_doc_collapsed(row, cx);
                })),
            )
        })
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.text_muted)
                .child(format!("#{}", row + 1)),
        )
        .children(doc.id_preview.as_ref().map(|id| {
            div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .px(px(layout::SPACE_XS))
                .py(px(1.))
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.element_hover)
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .text_color(t.accent)
                .child(format!("_id: {id}"))
        }))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .text_color(t.text_faint)
                .child(field_label),
        )
        .when(edited, |header| {
            header.child(
                div()
                    .flex_shrink_0()
                    .px(px(layout::SPACE_XS))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .bg(t.edited)
                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                    .text_color(t.text)
                    .child("Edited"),
            )
        })
        .when(marked, |header| {
            header.child(
                div()
                    .flex_shrink_0()
                    .px(px(layout::SPACE_XS))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .bg(t.danger.over(t.bg, 0.22))
                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                    .text_color(t.danger)
                    .child("Marked for delete"),
            )
        })
        .child(
            div()
                .ml_auto()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(2.))
                .when(!copied, |actions| {
                    actions
                        .opacity(0.)
                        .group_hover(group.clone(), |style| style.opacity(1.))
                })
                .child(copy_btn)
                .child(inspect_btn)
                .children(delete_btn),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_doc_field(
    row: usize,
    key: &str,
    value: &DocValue,
    path: &str,
    depth: usize,
    doc_view: &DocumentViewState,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let field_group: SharedString = format!("doc-f-{row}-{path}").into();
    let key_color = if depth == 0 && key == "_id" {
        t.accent
    } else {
        t.text_muted
    };
    let indent = px(depth as f32 * 16.0);
    let copy_value = value.copy_text();
    let copy_id: SharedString = format!("doc-copy-val-{row}-{path}").into();

    let copy_button = div()
        .flex_shrink_0()
        .opacity(0.)
        .group_hover(field_group.clone(), |style| style.opacity(1.))
        .child(
            icon_button(copy_id, icon::COPY, Tone::Quiet, Control::Inline, t)
                .tooltip("Copy value")
                .on_click(cx.listener(move |workspace, _, _, cx| {
                    workspace.copy_doc_value(copy_value.clone(), cx);
                })),
        );

    let type_pill = doc_view.show_types.then(|| {
        div()
            .flex_shrink_0()
            .px(px(layout::SPACE_XS))
            .rounded(px(layout::RADIUS_CONTROL))
            .bg(t.element_hover)
            .text_size(px(layout::chrome(layout::TEXT_XS)))
            .text_color(t.text_faint)
            .child(value.type_badge())
    });

    match value {
        DocValue::Object(children) => {
            let expandable = !children.is_empty() && depth < MAX_TREE_DEPTH;
            let expanded = expandable && doc_view.is_path_expanded(row, path);
            let toggle_path = path.to_string();
            let toggle_id: SharedString = format!("doc-toggle-{row}-{path}").into();

            let header = div()
                .group(field_group)
                .w_full()
                .pl(indent)
                .py(px(1.))
                .rounded(px(layout::RADIUS_CONTROL))
                .hover(|style| style.bg(t.element_hover))
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .child(if expandable {
                    icon_button(
                        toggle_id,
                        if expanded {
                            icon::CHEVRON_DOWN
                        } else {
                            icon::CHEVRON_RIGHT
                        },
                        Tone::Quiet,
                        Control::Inline,
                        t,
                    )
                    .on_click(cx.listener(move |workspace, _, _, cx| {
                        workspace.toggle_doc_path(row, toggle_path.clone(), cx);
                    }))
                    .into_any_element()
                } else {
                    div().w(px(Control::Inline.height())).into_any_element()
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(key_color)
                        .child(format!("{key}:")),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_color(t.text_faint)
                        .child(if children.is_empty() {
                            "{}".to_string()
                        } else {
                            format!("Object ({})", children.len())
                        }),
                )
                .child(div().flex_1())
                .children(type_pill)
                .child(copy_button);

            if !expanded {
                return header.into_any_element();
            }

            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(header)
                .children(children.iter().map(|child| {
                    let child_path = format!("{path}.{}", child.key);
                    render_doc_field(
                        row,
                        &child.key,
                        &child.value,
                        &child_path,
                        depth + 1,
                        doc_view,
                        t,
                        cx,
                    )
                }))
                .into_any_element()
        }
        DocValue::Array(items) => {
            let expandable = !items.is_empty() && depth < MAX_TREE_DEPTH;
            let expanded = expandable && doc_view.is_path_expanded(row, path);
            let toggle_path = path.to_string();
            let toggle_id: SharedString = format!("doc-toggle-{row}-{path}").into();

            let header = div()
                .group(field_group)
                .w_full()
                .pl(indent)
                .py(px(1.))
                .rounded(px(layout::RADIUS_CONTROL))
                .hover(|style| style.bg(t.element_hover))
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .child(if expandable {
                    icon_button(
                        toggle_id,
                        if expanded {
                            icon::CHEVRON_DOWN
                        } else {
                            icon::CHEVRON_RIGHT
                        },
                        Tone::Quiet,
                        Control::Inline,
                        t,
                    )
                    .on_click(cx.listener(move |workspace, _, _, cx| {
                        workspace.toggle_doc_path(row, toggle_path.clone(), cx);
                    }))
                    .into_any_element()
                } else {
                    div().w(px(Control::Inline.height())).into_any_element()
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(key_color)
                        .child(format!("{key}:")),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_color(t.text_faint)
                        .child(if items.is_empty() {
                            "[]".to_string()
                        } else {
                            format!("Array ({})", items.len())
                        }),
                )
                .child(div().flex_1())
                .children(type_pill)
                .child(copy_button);

            if !expanded {
                return header.into_any_element();
            }

            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(header)
                .children(items.iter().enumerate().map(|(idx, item)| {
                    let child_key = format!("[{idx}]");
                    let child_path = format!("{path}[{idx}]");
                    render_doc_field(
                        row,
                        &child_key,
                        item,
                        &child_path,
                        depth + 1,
                        doc_view,
                        t,
                        cx,
                    )
                }))
                .into_any_element()
        }
        DocValue::String(text) if is_long_text(text) => {
            let wrapped = doc_view.is_field_wrapped(row, path);
            let char_count = text.chars().count();
            let toggle_path = path.to_string();
            let wrap_id: SharedString = format!("doc-wrap-{row}-{path}").into();

            if !wrapped {
                let preview = single_line_preview(text, LONG_TEXT_PREVIEW_CHARS);
                div()
                    .group(field_group)
                    .w_full()
                    .pl(indent)
                    .py(px(1.))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .hover(|style| style.bg(t.element_hover))
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .child(div().w(px(Control::Inline.height())))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(key_color)
                            .child(format!("{key}:")),
                    )
                    .child(
                        value_cell()
                            .text_color(t.syntax_string)
                            .child(SelectableText::new(
                                value_text_id(row, path),
                                format!(r#""{preview}""#),
                            )),
                    )
                    .child(
                        button(
                            wrap_id,
                            format!("{} chars · Wrap", group_thousands(char_count as u64)),
                            Tone::Quiet,
                            Control::Inline,
                            t,
                        )
                        .on_click(cx.listener(
                            move |workspace, _, _, cx| {
                                workspace.toggle_doc_field_wrap(row, toggle_path.clone(), cx);
                            },
                        )),
                    )
                    .children(type_pill)
                    .child(copy_button)
                    .into_any_element()
            } else {
                let (shown, clipped) = truncate_display_text(text, FIELD_DISPLAY_LIMIT);
                div()
                    .group(field_group)
                    .w_full()
                    .pl(indent)
                    .py(px(2.))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .hover(|style| style.bg(t.element_hover))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(layout::SPACE_XS))
                            .child(div().w(px(Control::Inline.height())))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(key_color)
                                    .child(format!("{key}:")),
                            )
                            .child(
                                button(wrap_id, "Unwrap", Tone::Quiet, Control::Inline, t)
                                    .on_click(cx.listener(move |workspace, _, _, cx| {
                                        workspace.toggle_doc_field_wrap(
                                            row,
                                            toggle_path.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(div().flex_1())
                            .children(type_pill)
                            .child(copy_button),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .pl(px(Control::Inline.height() + layout::SPACE_SM))
                            .pr(px(layout::SPACE_SM))
                            .text_color(t.syntax_string)
                            .child(SelectableText::new(
                                value_text_id(row, path),
                                format!(r#""{shown}""#),
                            )),
                    )
                    .when(clipped, |block| {
                        block.child(
                            div()
                                .pl(px(Control::Inline.height() + layout::SPACE_SM))
                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                .text_color(t.text_faint)
                                .italic()
                                .child(format!(
                                    "Showing first {} of {} chars — Copy value for full text",
                                    group_thousands(FIELD_DISPLAY_LIMIT as u64),
                                    group_thousands(char_count as u64),
                                )),
                        )
                    })
                    .into_any_element()
            }
        }
        scalar => {
            let value_el = render_scalar_value(scalar, value_text_id(row, path), t);
            div()
                .group(field_group)
                .w_full()
                .pl(indent)
                .py(px(1.))
                .rounded(px(layout::RADIUS_CONTROL))
                .hover(|style| style.bg(t.element_hover))
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .child(div().w(px(Control::Inline.height())))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(key_color)
                        .child(format!("{key}:")),
                )
                .child(value_cell().child(value_el))
                .children(type_pill)
                .child(copy_button)
                .into_any_element()
        }
    }
}

/// `cmd+c` with text selected in a card copies that text, so part of a long
/// value can be taken; with nothing selected it falls through to the grid's
/// own copy, as before.
fn copy_selected_text(
    _: &mut Workspace,
    _: &CopySelection,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let text = TextSelection::selected_text(window, cx);
    let text = text.trim();
    if text.is_empty() {
        cx.propagate();
        return;
    }
    cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
}

/// The cell a field's value sits in: one line, cut short with an ellipsis.
///
/// The text truncates itself, so the cell does not clip. A clipping cell
/// would be the viewport the value's text selection auto-scrolls against,
/// and a one-line viewport is all edge zone: every drag along the value
/// would scroll the cards under it.
fn value_cell() -> Div {
    div().flex_1().min_w_0().text_ellipsis().whitespace_nowrap()
}

/// The selectable run of a field's value, unique within the page.
fn value_text_id(row: usize, path: &str) -> ElementId {
    ElementId::Name(format!("doc-value-{row}-{path}").into())
}

/// A scalar value, as text the mouse can select part of.
fn render_scalar_value(value: &DocValue, id: ElementId, t: Theme) -> AnyElement {
    let (text, color, italic): (SharedString, _, _) = match value {
        DocValue::ObjectId(hex) => (format!(r#"ObjectId("{hex}")"#).into(), t.accent, false),
        DocValue::String(s) => (format!(r#""{s}""#).into(), t.syntax_string, false),
        DocValue::Int32(n) | DocValue::Int64(n) | DocValue::Double(n) | DocValue::Decimal128(n) => {
            (n.clone().into(), t.syntax_number, false)
        }
        DocValue::Bool(b) => (
            (if *b { "true" } else { "false" }).into(),
            t.syntax_keyword,
            false,
        ),
        DocValue::Date(iso) => (iso.clone().into(), t.syntax_type, false),
        DocValue::Null => ("null".into(), t.text_faint, true),
        DocValue::Binary(s)
        | DocValue::Regex(s)
        | DocValue::Timestamp(s)
        | DocValue::JavaScript(s) => (s.clone().into(), t.text_muted, false),
        DocValue::Special { display, .. } => (display.clone().into(), t.text_muted, false),
        DocValue::Object(_) | DocValue::Array(_) => return div().into_any_element(),
    };
    div()
        .text_color(color)
        .when(italic, |value| value.italic())
        .child(SelectableText::new(id, text))
        .into_any_element()
}

thread_local! {
    static DOC_JSON_HIGHLIGHTER: RefCell<SyntaxHighlighter> =
        RefCell::new(SyntaxHighlighter::new("json"));
}

fn highlighted_json_lines(text: &str, syntax: &HighlightTheme) -> Vec<StyledText> {
    let highlights: Vec<(Range<usize>, HighlightStyle)> =
        DOC_JSON_HIGHLIGHTER.with_borrow_mut(|highlighter| {
            let new = Rope::from_str(text);
            let old = highlighter.text();
            let point = |rope: &Rope| {
                let end = rope.offset_to_point(rope.len());
                tree_sitter::Point::new(end.row, end.column)
            };
            let edit = tree_sitter::InputEdit {
                start_byte: 0,
                old_end_byte: old.len(),
                new_end_byte: new.len(),
                start_position: tree_sitter::Point::new(0, 0),
                old_end_position: point(old),
                new_end_position: point(&new),
            };
            highlighter.update(Some(edit), &new, None);
            highlighter.styles(&(0..text.len()), syntax)
        });

    let mut start = 0usize;
    text.split('\n')
        .map(|line| {
            let end = start + line.len();
            let runs: Vec<(Range<usize>, HighlightStyle)> = highlights
                .iter()
                .filter_map(|(range, style)| {
                    let clipped = range.start.max(start)..range.end.min(end);
                    (!clipped.is_empty())
                        .then(|| (clipped.start - start..clipped.end - start, *style))
                })
                .collect();
            start = end + 1;
            StyledText::new(line.to_string()).with_highlights(runs)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Column, Engine, Row};

    /// The cards are a virtual list whose unseen cards are only estimated, so
    /// the scrollbar has to count those estimates from the first frame and
    /// through a resize, not only the cards already scrolled past.
    #[gpui::test]
    fn the_scrollbar_covers_cards_not_yet_drawn(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, Render, Window, point, size};

        struct Cards(ListState);
        impl Render for Cards {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any_element()
                })
                .size_full()
            }
        }

        let cx = cx.add_empty_window();
        let state = ListState::new(0, ListAlignment::Top, px(0.));
        state.reset_with_uniform_height(100, px(50.));
        let view = cx.update(|_, cx| cx.new(|_| Cards(state.clone())));

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert_eq!(state.max_offset_for_scrollbar().y, px(4800.));

        cx.draw(point(px(0.), px(0.)), size(px(300.), px(200.)), |_, _| {
            view.into_any_element()
        });
        assert_eq!(state.max_offset_for_scrollbar().y, px(4800.));
    }

    /// Dragging along a value to select part of it must not scroll the
    /// cards: the selection's auto-scroll runs off the nearest clipping box
    /// around the text, and a one-line cell that clips has its top and
    /// bottom edge zones covering the whole line.
    #[gpui::test]
    fn dragging_across_a_value_selects_without_scrolling_the_cards(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, Modifiers, MouseButton, Render, Window, point, size};

        struct Cards(ListState);
        impl Render for Cards {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |ix, _, _| {
                    div()
                        .h(px(40.))
                        .w_full()
                        .flex()
                        .items_center()
                        .child(value_cell().child(SelectableText::new(
                            ElementId::Name(format!("value-{ix}").into()),
                            "a long value someone wants only part of, cut short here",
                        )))
                        .into_any_element()
                })
                .size_full()
            }
        }

        cx.update(gpui_component::init);
        let state = ListState::new(0, ListAlignment::Top, px(0.));
        state.reset_with_uniform_height(100, px(40.));
        let (_, cx) = cx.add_window_view(|window, cx| {
            let cards = cx.new(|_| Cards(state.clone()));
            gpui_component::Root::new(cards, window, cx)
        });
        cx.simulate_resize(size(px(400.), px(300.)));
        cx.run_until_parked();

        // Along the third card's value, rightwards, staying on its line.
        let none = Modifiers::default();
        let y = px(100.);
        cx.simulate_mouse_down(point(px(10.), y), MouseButton::Left, none);
        for x in [40., 120., 200., 280., 360.] {
            cx.simulate_mouse_move(point(px(x), y), MouseButton::Left, none);
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(100));
            cx.run_until_parked();
        }
        cx.simulate_mouse_up(point(px(360.), y), MouseButton::Left, none);
        cx.run_until_parked();

        let top = state.logical_scroll_top();
        assert_eq!((top.item_ix, top.offset_in_item), (0, px(0.)));
    }

    fn make_row(cells: Vec<Option<&str>>) -> Row {
        Row::try_from(
            cells
                .into_iter()
                .map(|c| c.map(str::to_string))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn engine_default_result_view_matches_document_preference() {
        assert!(Engine::MongoDb.prefers_document_view());
        assert_eq!(
            Engine::MongoDb.default_result_view(),
            ResultViewMode::Document
        );

        for engine in Engine::ALL {
            if engine == Engine::MongoDb {
                continue;
            }
            assert!(
                !engine.prefers_document_view(),
                "{engine:?} should not prefer document view"
            );
            assert_eq!(
                engine.default_result_view(),
                ResultViewMode::Table,
                "{engine:?} should default to table view"
            );
        }
    }

    #[test]
    fn parse_documents_omits_missing_keeps_null_and_orders_id_first() {
        let result = QueryResult {
            columns: vec![
                Column {
                    name: "name".into(),
                    data_type: Some("string".into()),
                },
                Column {
                    name: "_id".into(),
                    data_type: Some("objectId".into()),
                },
                Column {
                    name: "nickname".into(),
                    data_type: Some("string".into()),
                },
                Column {
                    name: "age".into(),
                    data_type: Some("int".into()),
                },
            ],
            rows: vec![
                make_row(vec![
                    Some("Alice"),
                    Some("507f1f77bcf86cd799439011"),
                    None,
                    Some("31"),
                ]),
                make_row(vec![
                    Some("Bob"),
                    Some("507f1f77bcf86cd799439012"),
                    None,
                    None,
                ]),
            ],
            cell_types: vec![
                vec!["string", "objectId", "null", "int"],
                vec!["string", "objectId", MISSING, MISSING],
            ],
            ..QueryResult::default()
        };

        let docs = parse_documents(&result);
        assert_eq!(docs.len(), 2);

        // Doc 0: _id first, explicit null kept for `nickname`.
        let keys0: Vec<&str> = docs[0].fields.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys0, vec!["_id", "name", "nickname", "age"]);
        assert_eq!(
            docs[0].fields[0].value,
            DocValue::ObjectId("507f1f77bcf86cd799439011".into())
        );
        assert_eq!(docs[0].fields[2].value, DocValue::Null);
        assert_eq!(docs[0].fields[3].value, DocValue::Int32("31".into()));
        assert_eq!(
            docs[0].id_preview.as_deref(),
            Some("507f1f77bcf86cd799439011")
        );

        // Doc 1: missing fields omitted completely.
        let keys1: Vec<&str> = docs[1].fields.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys1, vec!["_id", "name"]);
    }

    #[test]
    fn parse_nested_objects_arrays_and_extended_json_wrappers() {
        let nested_json = r#"{
            "refId": {"$oid": "65a0b1c2d3e4f5061728394a"},
            "createdAt": {"$date": "2026-01-15T12:30:00.000Z"},
            "bigCount": {"$numberLong": "9007199254740993"},
            "price": {"$numberDecimal": "19.99"},
            "wholeDouble": {"$numberDouble": "42.0"},
            "raw": {"$binary": {"base64": "AQID", "subType": "00"}},
            "matcher": {"$regularExpression": {"pattern": "^foo.*", "options": "i"}},
            "ts": {"$timestamp": {"t": 1700000000, "i": 1}},
            "tags": ["alpha", 7, true, null, {"nested": "ok"}]
        }"#;

        let parsed = parse_top_level_cell(Some(nested_json), Some("object")).unwrap();
        let DocValue::Object(fields) = parsed else {
            panic!("expected nested object");
        };
        let by_key = |k: &str| &fields.iter().find(|f| f.key == k).unwrap().value;

        assert_eq!(
            by_key("refId"),
            &DocValue::ObjectId("65a0b1c2d3e4f5061728394a".into())
        );
        assert_eq!(
            by_key("createdAt"),
            &DocValue::Date("2026-01-15T12:30:00.000Z".into())
        );
        assert_eq!(
            by_key("bigCount"),
            &DocValue::Int64("9007199254740993".into())
        );
        assert_eq!(by_key("price"), &DocValue::Decimal128("19.99".into()));
        assert_eq!(by_key("wholeDouble"), &DocValue::Double("42.0".into()));
        assert_eq!(
            by_key("raw"),
            &DocValue::Binary("BinData(0x00, 'AQID')".into())
        );
        assert_eq!(by_key("matcher"), &DocValue::Regex("/^foo.*/i".into()));
        assert_eq!(
            by_key("ts"),
            &DocValue::Timestamp("Timestamp({ t: 1700000000, i: 1 })".into())
        );
        assert_eq!(by_key("tags").type_badge(), "Array[5]");
    }

    #[test]
    fn long_text_detection_utf8_preview_and_wrap_overrides() {
        assert!(!is_long_text("short text"));
        assert!(is_long_text("line one\nline two"));
        assert!(is_long_text(&"a".repeat(LONG_TEXT_CHARS + 1)));

        // Multi-byte UTF-8 characters (CJK + emoji) must never panic on slicing.
        let multibyte = format!("你好世界🚀\n{}", "漢".repeat(120));
        assert!(is_long_text(&multibyte));
        let preview = single_line_preview(&multibyte, 10);
        assert!(preview.ends_with('…'));
        assert!(preview.contains('↵'));
        assert_eq!(preview.chars().count(), 11); // 10 chars + ellipsis

        let (trunc, was_clipped) = truncate_display_text(&multibyte, 6);
        assert!(was_clipped);
        assert_eq!(trunc.chars().count(), 6);

        // Global vs per-field XOR wrap resolution.
        let mut state = DocumentViewState::default();
        assert!(!state.wrap_long_text);
        assert!(!state.is_field_wrapped(0, "bio"));

        state.toggle_field_wrap(0, "bio".into());
        assert!(state.is_field_wrapped(0, "bio"));
        assert!(!state.is_field_wrapped(0, "title"));

        // Global wrap flips both: overridden field unwraps, untouched wraps.
        state.toggle_global_wrap();
        assert!(state.wrap_long_text);
        assert!(!state.is_field_wrapped(0, "bio"));
        assert!(state.is_field_wrapped(0, "title"));
    }

    #[test]
    fn expand_and_collapse_all_manage_nested_and_card_state() {
        let mut state = DocumentViewState::default();
        assert!(!state.is_path_expanded(0, "address"));

        state.toggle_path(0, "address".into());
        assert!(state.is_path_expanded(0, "address"));

        state.expand_all();
        assert!(state.default_nested_expanded);
        assert!(state.is_path_expanded(0, "address"));
        assert!(state.is_path_expanded(1, "meta.tags"));

        // First collapse_all collapses nested trees, keeping cards open.
        state.collapse_all(2);
        assert!(!state.default_nested_expanded);
        assert!(!state.is_path_expanded(0, "address"));
        assert!(state.collapsed_docs.is_empty());

        // Second collapse_all collapses document cards.
        state.collapse_all(2);
        assert!(state.collapsed_docs.contains(&0));
        assert!(state.collapsed_docs.contains(&1));

        // expand_all restores cards and expands nested trees.
        state.expand_all();
        assert!(state.collapsed_docs.is_empty());
        assert!(state.default_nested_expanded);
    }

    #[test]
    fn document_to_json_produces_valid_pretty_json_with_id_first() {
        let result = QueryResult {
            columns: vec![
                Column {
                    name: "title".into(),
                    data_type: Some("string".into()),
                },
                Column {
                    name: "_id".into(),
                    data_type: Some("objectId".into()),
                },
                Column {
                    name: "count".into(),
                    data_type: Some("int".into()),
                },
                Column {
                    name: "active".into(),
                    data_type: Some("bool".into()),
                },
                Column {
                    name: "meta".into(),
                    data_type: Some("object".into()),
                },
            ],
            rows: vec![make_row(vec![
                Some("Hello \"World\""),
                Some("507f1f77bcf86cd799439011"),
                Some("42"),
                Some("true"),
                Some(r#"{"created": {"$date": "2026-01-01T00:00:00.000Z"}}"#),
            ])],
            cell_types: vec![vec!["string", "objectId", "int", "bool", "object"]],
            ..QueryResult::default()
        };

        let docs = parse_documents(&result);
        let json = document_to_json(&docs[0]);
        let id_pos = json.find("\"_id\"").unwrap();
        let title_pos = json.find("\"title\"").unwrap();
        assert!(id_pos < title_pos, "_id must come before title:\n{json}");

        let roundtrip: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(roundtrip["_id"]["$oid"], "507f1f77bcf86cd799439011");
        assert_eq!(roundtrip["title"], "Hello \"World\"");
        assert_eq!(roundtrip["count"], 42);
        assert_eq!(roundtrip["active"], true);
        assert_eq!(
            roundtrip["meta"]["created"]["$date"],
            "2026-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn summarize_fields_computes_coverage_and_detects_type_drift() {
        let result = QueryResult {
            columns: vec![
                Column {
                    name: "_id".into(),
                    data_type: Some("objectId".into()),
                },
                Column {
                    name: "status".into(),
                    data_type: Some("mixed".into()),
                },
                Column {
                    name: "note".into(),
                    data_type: Some("string".into()),
                },
                Column {
                    name: "score".into(),
                    data_type: Some("mixed".into()),
                },
            ],
            rows: vec![
                make_row(vec![Some("1"), Some("active"), Some("hi"), Some("10")]),
                make_row(vec![Some("2"), Some("inactive"), None, Some("high")]),
                make_row(vec![Some("3"), None, None, Some("20")]),
            ],
            cell_types: vec![
                vec!["objectId", "string", "string", "int"],
                vec!["objectId", "string", MISSING, "string"],
                vec!["objectId", "null", MISSING, "int"],
            ],
            ..QueryResult::default()
        };

        let docs = parse_documents(&result);
        let summary = summarize_fields(&docs);

        assert_eq!(summary[0].name, "_id");
        assert_eq!(summary[0].presence_pct, 100);
        assert!(!summary[0].has_drift);

        // `status` has String and Null -> nullable, NOT mixed-type drift.
        let status = summary.iter().find(|s| s.name == "status").unwrap();
        assert_eq!(status.present_count, 3);
        assert_eq!(status.presence_pct, 100);
        assert_eq!(status.types, vec![BsonKind::String, BsonKind::Null]);
        assert!(!status.has_drift);

        // `note` present in 1 of 3 docs -> 33%.
        let note = summary.iter().find(|s| s.name == "note").unwrap();
        assert_eq!(note.present_count, 1);
        assert_eq!(note.presence_pct, 33);
        assert!(!note.has_drift);

        // `score` has Int32 and String -> schema drift!
        let score = summary.iter().find(|s| s.name == "score").unwrap();
        assert_eq!(score.present_count, 3);
        assert_eq!(score.presence_pct, 100);
        assert_eq!(score.types, vec![BsonKind::Int32, BsonKind::String]);
        assert!(score.has_drift);
    }

    #[test]
    fn parse_extended_json_edge_cases_and_fallbacks() {
        let json = r#"{
            "legacyDate": {"$date": {"$numberLong": "1700000000000"}},
            "smallInt": {"$numberInt": "7"},
            "fnWithScope": {"$code": "function() { return x; }", "$scope": {"x": 1}},
            "min": {"$minKey": 1},
            "max": {"$maxKey": 1},
            "undef": {"$undefined": true},
            "emptyObj": {},
            "emptyArr": []
        }"#;
        let parsed = parse_top_level_cell(Some(json), Some("object")).unwrap();
        let DocValue::Object(fields) = parsed else {
            panic!("expected object");
        };
        let by_key = |k: &str| &fields.iter().find(|f| f.key == k).unwrap().value;

        assert_eq!(by_key("legacyDate").kind(), BsonKind::Date);
        assert_eq!(by_key("smallInt"), &DocValue::Int32("7".into()));
        assert_eq!(
            by_key("fnWithScope"),
            &DocValue::JavaScript("function() { return x; }".into())
        );
        assert_eq!(by_key("min").kind(), BsonKind::MinKey);
        assert_eq!(by_key("max").kind(), BsonKind::MaxKey);
        assert_eq!(by_key("undef").kind(), BsonKind::Undefined);
        assert_eq!(by_key("emptyObj").type_badge(), "Object{0}");
        assert_eq!(by_key("emptyArr").type_badge(), "Array[0]");

        // Malformed JSON cell falls back cleanly to String without panicking.
        assert_eq!(
            parse_top_level_cell(Some("{not valid json"), Some("object")),
            Some(DocValue::String("{not valid json".into()))
        );
    }

    #[test]
    fn doc_value_copy_text_and_untyped_rows() {
        let result = QueryResult {
            columns: vec![
                Column {
                    name: "id".into(),
                    data_type: None,
                },
                Column {
                    name: "payload".into(),
                    data_type: None,
                },
            ],
            rows: vec![make_row(vec![Some("1"), Some(r#"{"a": 1}"#)])],
            cell_types: Vec::new(),
            ..QueryResult::default()
        };

        let docs = parse_documents(&result);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].fields[0].value.copy_text(), "1");
        assert_eq!(docs[0].fields[1].value.kind(), BsonKind::Object);
        assert!(docs[0].fields[1].value.copy_text().contains("\"a\": 1"));

        // Empty result yields empty docs and empty field summary.
        let empty = parse_documents(&QueryResult::default());
        assert!(empty.is_empty());
        assert!(summarize_fields(&empty).is_empty());
    }
}
