//! Browsing a collection: the statements an object tab generates and the sort
//! a header click splices into a buffer. The Mongo arms of
//! `explorer::preview_sql`, `sql::is_generated_select`, `sql::order_by` and
//! `sql::with_order_by` end here.
//!
//! A sort is spliced by editing the statement's text at the byte spans the
//! parse found, never by printing the parse back out, so every comment and
//! every spelling the user chose outside the sort survives.

use std::ops::Range;

use super::{
    Call, CursorMethod, JS_OPERATORS, Method, Statement, Target, Value, classify, integer,
    is_generated_write, parse, quoted, writable_field,
};
use crate::filter::{Conjunction, Operator};
use crate::sql::{SortKey, Verdict};

/// How a header click names a field in a sort: `filter::sort_expression`'s
/// Mongo arm. `None` for a field a sort document cannot name.
pub(crate) fn sort_field(field: &str) -> Option<String> {
    writable_field(field).then(|| quoted(field))
}

/// A sort document's keys, or `None` for one that is not a plain list of
/// fields each `1` or `-1` -- a `$meta` sort, or `"asc"` -- since a header
/// click would have to reprint it.
fn sort_keys(value: &Value) -> Option<Vec<SortKey>> {
    let Value::Document(fields) = value else {
        return None;
    };
    fields
        .iter()
        .map(|(name, direction)| {
            let ascending = match integer(direction)? {
                1 => true,
                -1 => false,
                _ => return None,
            };
            Some(SortKey::new(quoted(name), ascending))
        })
        .collect()
}

/// `keys` as a sort document. `None` for a key that is not a quoted field
/// name -- the positional key `filter::sort_expression` falls back to names
/// nothing here -- or names an operator.
fn sort_document(keys: &[SortKey]) -> Option<String> {
    let fields = keys
        .iter()
        .map(|key| {
            let name: String = serde_json::from_str(key.expression.trim()).ok()?;
            let direction = match key.ascending {
                true => 1,
                false => -1,
            };
            (!name.is_empty() && !name.starts_with('$'))
                .then(|| format!("{}: {direction}", quoted(&name)))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!("{{{}}}", fields.join(", ")))
}

/// Where a statement's sort stands, or would.
enum Site {
    /// `find`'s `.sort(…)`: the call from its `.`, and its one argument.
    Call {
        call: Range<usize>,
        argument: Range<usize>,
        keys: Value,
    },
    /// A pipeline's last stage before any trailing `$skip` and `$limit`,
    /// when it is `{$sort: …}`.
    Stage { stage: Range<usize>, keys: Value },
    /// Where a sort goes on a statement without one: after `find(…)`, or as a
    /// pipeline stage, with the separators that stand before and after it.
    Absent {
        at: usize,
        stage: bool,
        around: (&'static str, &'static str),
    },
}

/// A `$skip` or `$limit` stage.
fn pages(stage: &Value) -> bool {
    matches!(stage, Value::Document(fields)
        if fields.len() == 1 && matches!(fields[0].0.as_str(), "$skip" | "$limit"))
}

/// Only a `find` or an `aggregate` that reads, read whole and alone. Anything
/// else -- a write, a command, an `explain`, a statement that does not parse
/// -- has no sort this will touch, as `sql::with_order_by` refuses what it
/// cannot parse cleanly.
fn site(text: &str) -> Option<Site> {
    if classify(text) != Verdict::READ {
        return None;
    }
    let statements = parse(text).ok()?;
    let [
        Statement {
            target: Target::Collection { call, cursor, .. },
            ..
        },
    ] = statements.as_slice()
    else {
        return None;
    };
    if cursor
        .iter()
        .any(|link| link.method == CursorMethod::Explain)
    {
        return None;
    }
    let sorts: Vec<_> = cursor
        .iter()
        .filter(|link| link.method == CursorMethod::Sort)
        .collect();
    let sorted_by_options = matches!(
        call.args.get(2).map(|options| &options.value),
        Some(Value::Document(fields)) if fields.iter().any(|(name, _)| name == "sort")
    );
    match call.method {
        // A sort in the options is not where a click would edit one, and the
        // server takes only one of the two.
        Method::Find if sorted_by_options => None,
        Method::Find => match sorts.as_slice() {
            [] => Some(Site::Absent {
                at: call.span.end,
                stage: false,
                around: ("", ""),
            }),
            [sort] => match sort.args.as_slice() {
                [argument] => Some(Site::Call {
                    call: sort.span.clone(),
                    argument: argument.span.clone(),
                    keys: argument.value.clone(),
                }),
                _ => None,
            },
            // The later one wins in mongosh; which one a click should edit is
            // a guess.
            _ => None,
        },
        // `aggregate`'s cursor has no `sort`; one chained there is an error
        // the server should report, not one to edit around.
        Method::Aggregate if sorts.is_empty() => {
            let pipeline = call.args.first()?;
            let Value::Array(stages) = &pipeline.value else {
                return None;
            };
            if stages.len() != pipeline.items.len() {
                return None;
            }
            // A sort after `$skip` or `$limit` would order only the page they
            // kept, so it stands before them, as `ORDER BY` stands before
            // `LIMIT`.
            let paging = stages.len() - stages.iter().rev().take_while(|s| pages(s)).count();
            let before = paging.checked_sub(1);
            match (
                before.map(|at| &stages[at]),
                before,
                pipeline.items.get(paging),
            ) {
                (Some(Value::Document(fields)), Some(at), _)
                    if fields.len() == 1 && fields[0].0 == "$sort" =>
                {
                    Some(Site::Stage {
                        stage: pipeline.items[at].clone(),
                        keys: fields[0].1.clone(),
                    })
                }
                (_, Some(at), _) => Some(Site::Absent {
                    at: pipeline.items[at].end,
                    stage: true,
                    around: (", ", ""),
                }),
                (_, None, Some(first)) => Some(Site::Absent {
                    at: first.start,
                    stage: true,
                    around: ("", ", "),
                }),
                (_, None, None) => Some(Site::Absent {
                    at: pipeline.span.start + 1,
                    stage: true,
                    around: ("", ""),
                }),
            }
        }
        _ => None,
    }
}

/// `sql::order_by` for a mongosh statement: the keys of a `find`'s `.sort(…)`
/// or an `aggregate`'s last `$sort` stage before any trailing `$skip` and
/// `$limit`. `Some(empty)` for one that
/// could carry a sort and does not; `None` for anything this cannot say
/// without guessing.
pub(crate) fn order_by(text: &str) -> Option<Vec<SortKey>> {
    match site(text)? {
        Site::Call { keys, .. } | Site::Stage { keys, .. } => sort_keys(&keys),
        Site::Absent { .. } => Some(Vec::new()),
    }
}

/// `sql::with_order_by` for a mongosh statement: `text` sorted by `keys`, or
/// with its sort removed when `keys` is empty.
///
/// A `find`'s existing `.sort(…)` has its argument replaced, or a `.sort(…)`
/// goes directly after `find(…)`. An `aggregate`'s `$sort` stage standing
/// last before any trailing `$skip` and `$limit` is replaced, or one goes
/// there. Nothing else in the text moves.
///
/// The result is read back before it is returned, so a splice that landed
/// anywhere but where it was aimed is refused rather than run.
pub(crate) fn with_order_by(text: &str, keys: &[SortKey]) -> Option<String> {
    let document = sort_document(keys)?;
    let stage = format!("{{\"$sort\": {document}}}");
    let mut sorted = text.to_owned();
    match (site(text)?, keys.is_empty()) {
        (Site::Absent { .. }, true) => return Some(sorted),
        (
            Site::Absent {
                at, stage: false, ..
            },
            false,
        ) => {
            sorted.insert_str(at, &format!(".sort({document})"));
        }
        (
            Site::Absent {
                at,
                around: (lead, trail),
                ..
            },
            false,
        ) => {
            sorted.insert_str(at, &format!("{lead}{stage}{trail}"));
        }
        (Site::Call { argument, .. }, false) => sorted.replace_range(argument, &document),
        (Site::Stage { stage: span, .. }, false) => sorted.replace_range(span, &stage),
        (Site::Call { call, .. }, true) => sorted.replace_range(own_line(text, call), ""),
        (Site::Stage { stage, .. }, true) => sorted.replace_range(listed(text, stage)?, ""),
    }
    (sort_document(&order_by(&sorted)?)? == document).then_some(sorted)
}

/// `span`, widened to its whole line when nothing else stands on it, so a
/// chained call removed from a line of its own leaves no blank line behind.
fn own_line(text: &str, span: Range<usize>) -> Range<usize> {
    let Some(newline) = text[..span.start].rfind('\n') else {
        return span;
    };
    let alone = text[newline + 1..span.start].trim().is_empty()
        && text[span.end..]
            .split('\n')
            .next()
            .unwrap_or_default()
            .trim()
            .is_empty();
    match (alone, text[..newline].ends_with('\r')) {
        (true, true) => newline - 1..span.end,
        (true, false) => newline..span.end,
        (false, _) => span,
    }
}

/// A pipeline stage's span, widened to take one comma beside it: the one
/// before it, else the one after it with the spaces that follow it (and its
/// line, when nothing else is left on it). `None` when a comment stands between the stage and
/// every comma and the stage is not alone in the pipeline, since which comma
/// belongs to it is then a guess.
fn listed(text: &str, stage: Range<usize>) -> Option<Range<usize>> {
    let before = text[..stage.start].trim_end();
    if before.ends_with(',') {
        return Some(before.len() - 1..stage.end);
    }
    let after = text[stage.end..].trim_start();
    let next = text.len() - after.len();
    match after.chars().next() {
        Some(',') => {
            let rest = &after[1..];
            let spaces = rest.len() - rest.trim_start_matches([' ', '\t']).len();
            Some(own_line(text, stage.start..next + 1 + spaces))
        }
        Some(']') if before.ends_with('[') => Some(stage),
        _ => None,
    }
}

/// Compass-style find options for a MongoDB collection preview tab.
///
/// Empty string fields mean "not set" and emit nothing, so `FindOptions::default()`
/// produces the exact same statement as [`find_preview`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FindOptions {
    /// Projection document (e.g. `{"name": 1, "email": 1}`), empty for none.
    pub(crate) projection: String,
    /// Index hint: quoted index name (`"email_1"`) or key document (`{"email": 1}`).
    pub(crate) hint: String,
    /// Collation document (e.g. `{"locale": "en", "strength": 2}`), empty for default.
    pub(crate) collation: String,
    /// Server-side query time limit in milliseconds (positive integer).
    pub(crate) max_time_ms: Option<u64>,
}

impl FindOptions {
    pub(crate) fn is_empty(&self) -> bool {
        self.projection.trim().is_empty()
            && self.hint.trim().is_empty()
            && self.collation.trim().is_empty()
            && self.max_time_ms.is_none()
    }
}

/// A collection's page, as an object tab runs it: `explorer::preview_sql`'s
/// Mongo arm. `filter` is a filter document's text, empty for every document.
/// A zero offset is left out, as the SQL previews leave out `OFFSET 0`.
pub(crate) fn find_preview(
    collection: &str,
    filter: &str,
    limit: Option<usize>,
    offset: usize,
) -> String {
    find_preview_with_options(collection, filter, &FindOptions::default(), limit, offset)
}

/// [`find_preview`] extended with Compass-style find options: optional
/// projection as `find`'s second argument, then cursor methods in canonical
/// order (`.hint()`, `.collation()`, `.maxTimeMS()`, `.skip()`, `.limit()`).
/// `with_order_by` splices `.sort()` directly after `find(...)`.
pub(crate) fn find_preview_with_options(
    collection: &str,
    filter: &str,
    options: &FindOptions,
    limit: Option<usize>,
    offset: usize,
) -> String {
    let projection = options.projection.trim();
    let mut statement = if projection.is_empty() {
        format!("{}.find({})", handle(collection), or_all(filter))
    } else {
        format!(
            "{}.find({}, {projection})",
            handle(collection),
            or_all(filter)
        )
    };
    let hint = options.hint.trim();
    if !hint.is_empty() {
        statement.push_str(&format!(".hint({hint})"));
    }
    let collation = options.collation.trim();
    if !collation.is_empty() {
        statement.push_str(&format!(".collation({collation})"));
    }
    if let Some(ms) = options.max_time_ms {
        statement.push_str(&format!(".maxTimeMS({ms})"));
    }
    if offset > 0 {
        statement.push_str(&format!(".skip({offset})"));
    }
    if let Some(limit) = limit {
        statement.push_str(&format!(".limit({limit})"));
    }
    statement
}

/// The read that finds the document one generated `updateOne` or `deleteOne`
/// writes, as an apply reads it again before sending the write: the `find` of
/// the write's own `{_id: <literal>}`, written as [`find_preview`] writes a
/// page and handed back only when [`is_generated_read`] admits it.
///
/// `None` for anything but exactly one such write that
/// [`is_generated_write`] admits alone: an `insertOne` has no document to read,
/// and a draft of several statements is read one statement at a time.
pub(crate) fn row_reread(text: &str) -> Option<String> {
    if !is_generated_write(text) {
        return None;
    }
    let statements = parse(text).ok()?;
    let [
        Statement {
            target:
                Target::Collection {
                    database: None,
                    collection,
                    call,
                    cursor,
                },
            ..
        },
    ] = statements.as_slice()
    else {
        return None;
    };
    if !cursor.is_empty() || !matches!(call.method, Method::UpdateOne | Method::DeleteOne) {
        return None;
    }
    let filter = text.get(call.args.first()?.span.clone())?;
    let read = find_preview(collection, filter, None, 0);
    is_generated_read(&read).then_some(read)
}

/// The size of what [`find_preview`] pages through: `explorer::count_sql`'s
/// Mongo arm.
pub(crate) fn count_documents(collection: &str, filter: &str) -> String {
    format!("{}.countDocuments({})", handle(collection), or_all(filter))
}

/// By `getCollection` rather than as a property, so any name -- one with a
/// space, a dash, or a method's name -- is the string it is.
pub(crate) fn handle(collection: &str) -> String {
    format!("db.getCollection({})", quoted(collection))
}

fn or_all(filter: &str) -> &str {
    match filter.trim() {
        "" => "{}",
        filter => filter,
    }
}

/// `sql::is_generated_select` for a mongosh statement: whether `text` is a
/// statement an object tab could have generated, and nothing else.
///
/// Read whole and then written again from its own parts -- the collection, the
/// filter's text, optional projection, sort, hint, collation, maxTimeMS, skip,
/// and limit -- with the builders above, and admitted only when that is `text`
/// exactly. Every user-supplied document (filter, projection, document hint,
/// collation) is checked against [`runs_code`] so server-side JavaScript is
/// refused at any depth, and `classify` must agree it is a pure read. A limit,
/// skip, or maxTimeMS of zero is refused.
pub(crate) fn is_generated_read(text: &str) -> bool {
    let Ok(statements) = parse(text) else {
        return false;
    };
    let [
        Statement {
            target:
                Target::Collection {
                    database: None,
                    collection,
                    call,
                    cursor,
                },
            ..
        },
    ] = statements.as_slice()
    else {
        return false;
    };
    let rebuilt = match call.method {
        Method::CountDocuments if cursor.is_empty() => match call.args.as_slice() {
            [filter] if matches!(filter.value, Value::Document(_)) && !runs_code(&filter.value) => {
                Some(count_documents(collection, &text[filter.span.clone()]))
            }
            _ => None,
        },
        Method::Find => {
            let (filter, projection) = match call.args.as_slice() {
                [filter] => (filter, None),
                [filter, projection] => (filter, Some(projection)),
                _ => return false,
            };
            if !matches!(filter.value, Value::Document(_)) || runs_code(&filter.value) {
                return false;
            }
            let projection_text = match projection {
                None => None,
                Some(projection) => {
                    if !matches!(projection.value, Value::Document(_))
                        || runs_code(&projection.value)
                    {
                        return false;
                    }
                    Some(&text[projection.span.clone()])
                }
            };
            paged_find(
                text,
                collection,
                &text[filter.span.clone()],
                projection_text,
                cursor.as_slice(),
            )
        }
        _ => None,
    };
    rebuilt.as_deref() == Some(text) && classify(text) == Verdict::READ
}

/// A `find`'s chain written again the way [`find_preview_with_options`] and
/// [`with_order_by`] write it, or `None` for a chain neither writes.
///
/// Enforces canonical order: `Sort`, `Hint`, `Collation`, `MaxTimeMs`, `Skip`,
/// `Limit`, each at most once, with no duplicates or extra cursor methods.
fn paged_find(
    text: &str,
    collection: &str,
    filter: &str,
    projection: Option<&str>,
    mut chain: &[Call<CursorMethod>],
) -> Option<String> {
    fn take<'a>(
        chain: &mut &'a [Call<CursorMethod>],
        method: CursorMethod,
    ) -> Option<&'a Call<CursorMethod>> {
        if let Some((head, tail)) = chain.split_first()
            && head.method == method
        {
            *chain = tail;
            Some(head)
        } else {
            None
        }
    }
    let sort = take(&mut chain, CursorMethod::Sort);
    let hint = match take(&mut chain, CursorMethod::Hint) {
        Some(call) => {
            let [arg] = call.args.as_slice() else {
                return None;
            };
            match &arg.value {
                Value::String(name) if !name.is_empty() => text[arg.span.clone()].to_owned(),
                Value::Document(_) if !runs_code(&arg.value) => text[arg.span.clone()].to_owned(),
                _ => return None,
            }
        }
        None => String::new(),
    };
    let collation = match take(&mut chain, CursorMethod::Collation) {
        Some(call) => {
            let [arg] = call.args.as_slice() else {
                return None;
            };
            if !matches!(arg.value, Value::Document(_)) || runs_code(&arg.value) {
                return None;
            }
            text[arg.span.clone()].to_owned()
        }
        None => String::new(),
    };
    let max_time_ms = match take(&mut chain, CursorMethod::MaxTimeMs) {
        Some(call) => {
            let [arg] = call.args.as_slice() else {
                return None;
            };
            let ms = integer(&arg.value)
                .and_then(|n| u64::try_from(n).ok())
                .filter(|&n| n > 0)?;
            Some(ms)
        }
        None => None,
    };
    let offset = match take(&mut chain, CursorMethod::Skip) {
        Some(call) => {
            let [arg] = call.args.as_slice() else {
                return None;
            };
            integer(&arg.value)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)?
        }
        None => 0,
    };
    let limit = match take(&mut chain, CursorMethod::Limit) {
        Some(call) => {
            let [arg] = call.args.as_slice() else {
                return None;
            };
            let n = integer(&arg.value)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)?;
            Some(n)
        }
        None => None,
    };
    if !chain.is_empty() {
        return None;
    }
    let options = FindOptions {
        projection: projection.unwrap_or_default().to_owned(),
        hint,
        collation,
        max_time_ms,
    };
    let preview = find_preview_with_options(collection, filter, &options, limit, offset);
    match sort {
        None => Some(preview),
        Some(sort) => {
            let [argument] = sort.args.as_slice() else {
                return None;
            };
            with_order_by(&preview, &sort_keys(&argument.value)?)
        }
    }
}

/// Whether a filter runs JavaScript on the server -- `$where`, `$function`,
/// `$accumulator` -- at any depth, or holds a string where `$and`, `$or` or
/// `$nor` takes a document: a raw bar that was not one document
/// ([`raw_filter`]).
fn runs_code(value: &Value) -> bool {
    match value {
        Value::Document(fields) => fields.iter().any(|(key, value)| {
            let documents = matches!(
                value,
                Value::Array(items) if items.iter().all(|item| matches!(item, Value::Document(_)))
            );
            JS_OPERATORS.contains(&key.as_str())
                || (matches!(key.as_str(), "$and" | "$or" | "$nor") && !documents)
                || runs_code(value)
        }),
        Value::Array(items) => items.iter().any(runs_code),
        _ => false,
    }
}

/// Validates a single object literal with no server-side JavaScript operators
/// and no trailing code or comments outside the literal.
pub(crate) fn raw_document(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let open = "db.c.find(\n";
    let probe = format!("{open}{text}\n)");
    let statements = parse(&probe).ok()?;
    let [
        Statement {
            target: Target::Collection { call, cursor, .. },
            ..
        },
    ] = statements.as_slice()
    else {
        return None;
    };
    if !cursor.is_empty() {
        return None;
    }
    let [argument] = call.args.as_slice() else {
        return None;
    };
    (argument.span == (open.len()..open.len() + text.len())
        && matches!(argument.value, Value::Document(_))
        && !runs_code(&argument.value)
        && classify(&probe) == Verdict::READ)
        .then(|| text.to_owned())
}

/// Whether `text` parses as a single document containing a forbidden JS
/// operator (`$where`, `$function`, `$accumulator`), so callers can explain why
/// a syntactically valid document was refused.
pub(crate) fn contains_js_operator(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let open = "db.c.find(\n";
    let probe = format!("{open}{text}\n)");
    let Ok(statements) = parse(&probe) else {
        return false;
    };
    let [
        Statement {
            target: Target::Collection { call, cursor, .. },
            ..
        },
    ] = statements.as_slice()
    else {
        return false;
    };
    cursor.is_empty()
        && matches!(
            call.args.as_slice(),
            [argument] if argument.span == (open.len()..open.len() + text.len())
                && matches!(argument.value, Value::Document(_))
                && runs_code(&argument.value)
        )
}

/// Validates an index hint: a key document like `{email: 1}`, a quoted string
/// literal like `"email_1"` / `'email_1'`, or a bare index name like `email_1`
/// (safely JSON-quoted).
pub(crate) fn raw_hint(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.starts_with('{') {
        return raw_document(text);
    }
    if text.starts_with(['"', '\'']) {
        let open = "db.c.find({}).hint(\n";
        let probe = format!("{open}{text}\n)");
        let statements = parse(&probe).ok()?;
        let [
            Statement {
                target: Target::Collection { cursor, .. },
                ..
            },
        ] = statements.as_slice()
        else {
            return None;
        };
        let [hint_call] = cursor.as_slice() else {
            return None;
        };
        if hint_call.method != CursorMethod::Hint {
            return None;
        }
        let [argument] = hint_call.args.as_slice() else {
            return None;
        };
        if argument.span != (open.len()..open.len() + text.len()) {
            return None;
        }
        let Value::String(name) = &argument.value else {
            return None;
        };
        return (!name.is_empty()).then(|| quoted(name));
    }
    // Reject broken syntax, array literals, numbers, or injection tokens
    // rather than silently quoting them into an index name.
    if text.starts_with(['}', '[', ']'])
        || text.contains(['(', ')', ';', '{', '}', '\n', '\r'])
        || text.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(quoted(text))
}

/// Standard MongoDB collation presets offered by the Compass query bar.
pub(crate) fn collation_presets() -> &'static [(&'static str, &'static str)] {
    &[
        ("Default", ""),
        (
            "Case-insensitive (en)",
            r#"{"locale": "en", "strength": 2}"#,
        ),
        (
            "Case & Accent-insensitive (en)",
            r#"{"locale": "en", "strength": 1}"#,
        ),
        (
            "Numeric ordering (en)",
            r#"{"locale": "en", "numericOrdering": true}"#,
        ),
        ("Simple binary", r#"{"locale": "simple"}"#),
    ]
}

/// Builds a projection document of included (`1`) or excluded (`0`) fields.
/// Returns empty string when `fields` has no valid field names.
pub(crate) fn projection_document(include: bool, fields: &[String]) -> String {
    let flag = if include { 1 } else { 0 };
    let parts: Vec<String> = fields
        .iter()
        .filter(|field| !field.is_empty() && !field.starts_with('$'))
        .map(|field| format!("{}: {flag}", quoted(field)))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", parts.join(", "))
    }
}

/// Parses a plain projection document of `0`/`1`/`false`/`true` entries into
/// ordered `(field, included)` pairs. Returns `None` for expressions or invalid
/// documents.
pub(crate) fn projection_entries(text: &str) -> Option<Vec<(String, bool)>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(Vec::new());
    }
    let open = "db.c.find({}, \n";
    let probe = format!("{open}{text}\n)");
    let statements = parse(&probe).ok()?;
    let [
        Statement {
            target: Target::Collection { call, cursor, .. },
            ..
        },
    ] = statements.as_slice()
    else {
        return None;
    };
    if !cursor.is_empty() {
        return None;
    }
    let [_, projection] = call.args.as_slice() else {
        return None;
    };
    if projection.span != (open.len()..open.len() + text.len()) {
        return None;
    }
    let Value::Document(fields) = &projection.value else {
        return None;
    };
    fields
        .iter()
        .map(|(name, value)| {
            if name.is_empty() || name.starts_with('$') {
                return None;
            }
            let flag = match value {
                Value::Bool(b) => *b,
                other => match integer(other)? {
                    1 => true,
                    0 => false,
                    _ => return None,
                },
            };
            Some((name.clone(), flag))
        })
        .collect()
}

/// Quotes a field or index name as a JSON/mongosh string literal.
pub(crate) fn quoted_string(text: &str) -> String {
    quoted(text)
}

/// Parses a uniform inclusion (`true`) or exclusion (`false`) projection
/// document. Empty text returns `Some((true, Vec::new()))`.
pub(crate) fn projection_fields(text: &str) -> Option<(bool, Vec<String>)> {
    let entries = projection_entries(text)?;
    let Some((_, first)) = entries.first() else {
        return Some((true, Vec::new()));
    };
    let first = *first;
    entries
        .iter()
        .all(|(_, flag)| *flag == first)
        .then(|| (first, entries.into_iter().map(|(name, _)| name).collect()))
}

/// A raw filter bar's text as it goes into the filter: as typed when it is one
/// object literal and nothing else, else as a string, which the gate refuses
/// where a document belongs. So text that would close the `find(` early, add a
/// second argument or chain a method never reaches the statement as code, and
/// the refusal is still the gate's, said where the user can see it.
pub(crate) fn raw_filter(text: &str) -> String {
    let text = text.trim();
    let open = "db.c.find(\n";
    let probe = format!("{open}{text}\n)");
    let lone = match parse(&probe).as_deref() {
        Ok(
            [
                Statement {
                    target: Target::Collection { call, cursor, .. },
                    ..
                },
            ],
        ) => {
            cursor.is_empty()
                && matches!(
                    call.args.as_slice(),
                    [argument] if argument.span == (open.len()..open.len() + text.len())
                        && matches!(argument.value, Value::Document(_))
                )
        }
        _ => false,
    };
    match lone {
        true => text.to_owned(),
        false => quoted(text),
    }
}

/// Two bars' filters joined the way the bar below asks: `filter::derived_filter`'s
/// Mongo arm, which folds the stack left to right as it does a `WHERE`.
pub(crate) fn joined(conjunction: Conjunction, left: &str, right: &str) -> String {
    let operator = match conjunction {
        Conjunction::And => "$and",
        Conjunction::Or => "$or",
    };
    format!("{{\"{operator}\": [{left}, {right}]}}")
}

/// One field against one value under one operator, as a filter document:
/// `filter::filter_predicate`'s Mongo arm. `None` where the value does not add
/// up to a filter, or the field cannot be named in one.
///
/// `data_type` is the field's sampled type (`int | null`), which decides how
/// the typed text is written ([`literal`]). The substring operators match an
/// escaped `$regex`, so a `.` in the value is a dot.
pub(crate) fn filter_predicate(
    field: &str,
    data_type: Option<&str>,
    operator: Operator,
    value: &str,
) -> Option<String> {
    if !writable_field(field) {
        return None;
    }
    let literal = |value: &str| literal(data_type, value);
    let compared = |operator: &str| format!("{{\"{operator}\": {}}}", literal(value));
    let pattern = |pattern: String| format!("{{\"$regex\": {}}}", quoted(&pattern));
    let condition = match operator {
        Operator::Equals => compared("$eq"),
        Operator::NotEquals => compared("$ne"),
        Operator::Greater => compared("$gt"),
        Operator::GreaterOrEqual => compared("$gte"),
        Operator::Less => compared("$lt"),
        Operator::LessOrEqual => compared("$lte"),
        // Null or missing, as `{f: null}` matches on the server.
        Operator::IsNull => "null".to_owned(),
        Operator::IsNotNull => r#"{"$ne": null}"#.to_owned(),
        Operator::IsEmpty => r#"{"$eq": ""}"#.to_owned(),
        Operator::IsNotEmpty => r#"{"$ne": ""}"#.to_owned(),
        Operator::Contains => pattern(regex_escaped(value)),
        Operator::NotContains => format!("{{\"$not\": {}}}", pattern(regex_escaped(value))),
        Operator::StartsWith => pattern(format!("^{}", regex_escaped(value))),
        Operator::EndsWith => pattern(format!("{}$", regex_escaped(value))),
        Operator::Regex => pattern(value.to_owned()),
        Operator::InList | Operator::NotInList => {
            let items: Vec<_> = value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(literal)
                .collect();
            if items.is_empty() {
                return None;
            }
            let operator = match operator {
                Operator::NotInList => "$nin",
                _ => "$in",
            };
            format!("{{\"{operator}\": [{}]}}", items.join(", "))
        }
        Operator::Between => {
            let (low, high) = value.split_once("..")?;
            let (low, high) = (low.trim(), high.trim());
            if low.is_empty() || high.is_empty() {
                return None;
            }
            format!(
                "{{\"$gte\": {}, \"$lte\": {}}}",
                literal(low),
                literal(high)
            )
        }
        Operator::Exists => r#"{"$exists": true}"#.to_owned(),
        Operator::NotExists => r#"{"$exists": false}"#.to_owned(),
        Operator::BsonType => {
            let kind = value.trim();
            if kind.is_empty() {
                return None;
            }
            format!("{{\"$type\": {}}}", quoted(kind))
        }
        Operator::ArraySize => {
            let size: u64 = value.trim().parse().ok()?;
            let size = i64::try_from(size).ok()?;
            format!("{{\"$size\": {size}}}")
        }
    };
    Some(format!("{{{}: {condition}}}", quoted(field)))
}

/// `text` with every regex metacharacter escaped, so it matches itself.
fn regex_escaped(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if "\\^$.|?*+()[]{}".contains(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// The typed text as a literal of the field's type, where the field has one
/// type besides null: a number for a numeric field (`NumberDecimal` for a
/// decimal one, `NumberLong` past 32 bits), an `ObjectId` from its hex (its cell
/// text) or `ObjectId('…')`, an `ISODate`, a boolean. A string otherwise --
/// for a string field, a field of mixed or unknown type, or text that is not
/// one of those -- since a string matching nothing is the honest answer to a
/// value the field cannot hold.
fn literal(data_type: Option<&str>, value: &str) -> String {
    let types: Vec<&str> = data_type
        .unwrap_or_default()
        .split('|')
        .map(str::trim)
        .filter(|kind| !matches!(*kind, "" | "null"))
        .collect();
    let text = value.trim();
    let numeric = !types.is_empty()
        && types
            .iter()
            .all(|kind| matches!(*kind, "int" | "long" | "double" | "decimal"));
    let coerced = match types.as_slice() {
        _ if numeric => number_literal(text, types.contains(&"decimal")),
        ["objectId"] => object_id_literal(text),
        ["date"] => super::iso_millis(text).map(|_| format!("ISODate({})", quoted(text))),
        ["bool"] => matches!(text, "true" | "false").then(|| text.to_owned()),
        _ => None,
    };
    coerced.unwrap_or_else(|| quoted(value))
}

fn number_literal(text: &str, decimal: bool) -> Option<String> {
    if decimal {
        return super::decimal(text.to_owned())
            .ok()
            .map(|_| format!("NumberDecimal({})", quoted(text)));
    }
    if let Ok(n) = text.parse::<i64>() {
        return Some(match i32::try_from(n) {
            Ok(n) => n.to_string(),
            Err(_) => format!("NumberLong({})", quoted(&n.to_string())),
        });
    }
    text.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|n| format!("{n:?}"))
}

fn object_id_literal(text: &str) -> Option<String> {
    let hex_text = text
        .strip_prefix("ObjectId(")
        .and_then(|inner| inner.strip_suffix(')'))
        .map_or(text, |inner| inner.trim().trim_matches(['\'', '"']));
    match super::object_id(hex_text) {
        Ok(Value::ObjectId(Some(bytes))) => {
            Some(format!("ObjectId({})", quoted(&hex::encode(bytes))))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str, ascending: bool) -> SortKey {
        SortKey::new(quoted(name), ascending)
    }

    fn sorted(text: &str, keys: &[SortKey]) -> String {
        with_order_by(text, keys).unwrap_or_else(|| panic!("{text} was refused"))
    }

    #[test]
    fn a_mongo_reread_finds_the_document_its_write_names_by_id() {
        use super::super::{delete_row, update_batch};
        use crate::result_grid::{NewValue, PendingRow};

        let id = "65a4f1c0ffffffffffffff01";
        let types = vec![("_id".to_owned(), "objectId".to_owned())];
        let delete = delete_row("accounts", &[("_id", id)], &types).unwrap();
        let update = update_batch(&[PendingRow {
            table: "accounts".into(),
            keys: vec![("_id".into(), id.into())],
            sets: vec![("name".into(), NewValue::Value("Ada".into()))],
            types: types.clone(),
            ..PendingRow::default()
        }])
        .unwrap();
        let expected = find_preview("accounts", &format!("{{_id: ObjectId(\"{id}\")}}"), None, 0);
        for write in [
            delete.clone(),
            format!("{delete};"),
            update.clone(),
            format!("{update};"),
        ] {
            let read = row_reread(&write).unwrap_or_else(|| panic!("{write} has no re-read"));
            assert_eq!(read, expected, "{write}");
            assert!(is_generated_read(&read), "{read}");
        }
        for refused in [
            "db.getCollection(\"accounts\").insertOne({name: \"Ada\"})".to_owned(),
            format!("{update}\n{update}"),
            format!("{delete};\n{delete};"),
            "db.getCollection(\"accounts\").deleteMany({_id: 1})".to_owned(),
            "db.getCollection(\"accounts\").deleteOne({name: \"Ada\"})".to_owned(),
            "db.getCollection(\"accounts\").deleteOne({_id: {$gt: 1}})".to_owned(),
            "db.getCollection(\"accounts\").find({_id: 1})".to_owned(),
            "not a statement".to_owned(),
        ] {
            assert_eq!(row_reread(&refused), None, "{refused}");
        }
    }

    #[test]
    fn every_javascript_operator_is_full_to_the_classifier_and_refused_by_the_filter_bar() {
        for operator in JS_OPERATORS {
            for text in [
                format!("db.c.find({{{operator}: '1'}})"),
                format!("db.c.aggregate([{{$group: {{_id: 1, x: {{{operator}: {{}}}}}}}}])"),
                format!("db.runCommand({{find: 'c', filter: {{{operator}: '1'}}}})"),
            ] {
                assert_eq!(classify(&text), Verdict::FULL, "{text}");
            }
            // Read straight from the filter-bar rule: `is_generated_read` also
            // asks `classify`, so it would refuse an operator the classifier
            // rates Full even if this rule had lost it.
            let filter = |field: &str| {
                let text = format!("db.c.find({{{field}: '1'}})");
                match parse(&text).as_deref() {
                    Ok(
                        [
                            Statement {
                                target: Target::Collection { call, .. },
                                ..
                            },
                        ],
                    ) => call.args[0].value.clone(),
                    other => panic!("{text}: {other:?}"),
                }
            };
            assert!(!runs_code(&filter("a")), "the control filter was refused");
            assert!(
                runs_code(&filter(operator)),
                "{operator} passed the filter bar"
            );
        }
    }

    #[test]
    fn a_header_names_a_field_a_sort_can_name_and_no_other() {
        assert_eq!(sort_field("name").as_deref(), Some("\"name\""));
        assert_eq!(sort_field("say \"hi\"").as_deref(), Some(r#""say \"hi\"""#));
        // A dot is a path into a subdocument and a `$` an operator, so a
        // top-level field spelled with either would sort by something else.
        for field in ["a.b", "$x", ""] {
            assert_eq!(sort_field(field), None, "{field}");
        }
    }

    #[test]
    fn a_find_gets_its_sort_directly_after_find() {
        assert_eq!(
            sorted("db.c.find({a: 1}).limit(5)", &[key("b", true)]),
            r#"db.c.find({a: 1}).sort({"b": 1}).limit(5)"#
        );
        assert_eq!(
            sorted(
                "db.getCollection('c').find()",
                &[key("b", false), key("a", true)]
            ),
            r#"db.getCollection('c').find().sort({"b": -1, "a": 1})"#
        );
    }

    #[test]
    fn an_existing_sort_is_replaced_in_place_and_comments_survive() {
        let text = "// newest first\ndb.c.find({ /* all */ })\n  // the order\n  .sort({ at: -1 }) // here\n  .limit(5) // five";
        assert_eq!(order_by(text), Some(vec![key("at", false)]));
        assert_eq!(
            sorted(text, &[key("at", false), key("name", true)]),
            "// newest first\ndb.c.find({ /* all */ })\n  // the order\n  .sort({\"at\": -1, \"name\": 1}) // here\n  .limit(5) // five"
        );
        // A sort written before the limit or after it is the same sort.
        assert_eq!(
            sorted("db.c.find().limit(5).sort({a: 1})", &[key("a", false)]),
            r#"db.c.find().limit(5).sort({"a": -1})"#
        );
    }

    #[test]
    fn no_keys_takes_the_sort_out_and_its_line_with_it() {
        assert_eq!(
            sorted("db.c.find().sort({a: 1}).limit(5)", &[]),
            "db.c.find().limit(5)"
        );
        assert_eq!(
            sorted("db.c.find()\n  .sort({a: 1})\n  .limit(5)", &[]),
            "db.c.find()\n  .limit(5)"
        );
        assert_eq!(
            sorted("db.c.find()\r\n  .sort({a: 1})\r\n  .limit(5)", &[]),
            "db.c.find()\r\n  .limit(5)"
        );
        // Not the line when something else stands on it.
        assert_eq!(
            sorted("db.c.find()\n  .sort({a: 1}) // by a\n  .limit(5)", &[]),
            "db.c.find()\n   // by a\n  .limit(5)"
        );
        assert_eq!(sorted("db.c.find({a: 1})", &[]), "db.c.find({a: 1})");
    }

    #[test]
    fn a_pipeline_gets_a_trailing_sort_stage() {
        assert_eq!(
            sorted("db.c.aggregate([{ $match: {} }])", &[key("a", true)]),
            r#"db.c.aggregate([{ $match: {} }, {"$sort": {"a": 1}}])"#
        );
        assert_eq!(
            sorted("db.c.aggregate([])", &[key("a", true)]),
            r#"db.c.aggregate([{"$sort": {"a": 1}}])"#
        );
    }

    #[test]
    fn a_pipeline_sorts_before_its_trailing_skip_and_limit() {
        let text = "db.c.aggregate([{$match: {}}, {$skip: 20}, {$limit: 10}])";
        assert_eq!(order_by(text), Some(vec![]));
        assert_eq!(
            sorted(text, &[key("a", true)]),
            r#"db.c.aggregate([{$match: {}}, {"$sort": {"a": 1}}, {$skip: 20}, {$limit: 10}])"#
        );
        assert_eq!(
            sorted("db.c.aggregate([{$limit: 10}])", &[key("a", true)]),
            r#"db.c.aggregate([{"$sort": {"a": 1}}, {$limit: 10}])"#
        );

        let text = "db.c.aggregate([{$sort: {a: 1}}, {$limit: 10}])";
        assert_eq!(order_by(text), Some(vec![key("a", true)]));
        assert_eq!(
            sorted(text, &[key("b", false)]),
            r#"db.c.aggregate([{"$sort": {"b": -1}}, {$limit: 10}])"#
        );
        assert_eq!(sorted(text, &[]), "db.c.aggregate([{$limit: 10}])");
        assert_eq!(
            sorted(
                "db.c.aggregate([{$match: {}}, {$sort: {a: 1}}, {$skip: 5}])",
                &[]
            ),
            "db.c.aggregate([{$match: {}}, {$skip: 5}])"
        );
        // A `$limit` with a stage after it is not the page's.
        assert_eq!(
            sorted(
                "db.c.aggregate([{$limit: 10}, {$match: {}}])",
                &[key("a", true)]
            ),
            r#"db.c.aggregate([{$limit: 10}, {$match: {}}, {"$sort": {"a": 1}}])"#
        );
    }

    #[test]
    fn a_trailing_sort_stage_is_replaced_and_removed_with_its_comma() {
        let text = "db.c.aggregate([\n  { $match: {} }, // all\n  { $sort: { a: 1 } },\n])";
        assert_eq!(order_by(text), Some(vec![key("a", true)]));
        assert_eq!(
            sorted(text, &[key("b", false)]),
            "db.c.aggregate([\n  { $match: {} }, // all\n  {\"$sort\": {\"b\": -1}},\n])"
        );
        assert_eq!(
            sorted(text, &[]),
            "db.c.aggregate([\n  { $match: {} }, // all\n])"
        );
        assert_eq!(
            sorted("db.c.aggregate([{$sort: {a: 1}}, ])", &[]),
            "db.c.aggregate([])"
        );
        assert_eq!(
            sorted("db.c.aggregate([{$sort: {a: 1}}])", &[]),
            "db.c.aggregate([])"
        );
        // A `$sort` earlier in the pipeline is the user's, and a new one goes
        // after everything that is not paging.
        assert_eq!(
            sorted(
                "db.c.aggregate([{$sort: {a: 1}}, {$match: {}}])",
                &[key("b", true)]
            ),
            r#"db.c.aggregate([{$sort: {a: 1}}, {$match: {}}, {"$sort": {"b": 1}}])"#
        );
        // A comment between the stage and its comma: which comma goes is a
        // guess.
        assert_eq!(
            with_order_by(
                "db.c.aggregate([{$match: {}}, /* x */ {$sort: {a: 1}}])",
                &[]
            ),
            None
        );
    }

    #[test]
    fn what_is_not_a_reading_find_or_aggregate_is_refused() {
        for text in [
            "db.c.insertOne({a: 1})",
            "db.c.deleteMany({})",
            "db.c.findOne({})",
            "db.c.countDocuments({})",
            "db.c.distinct('a')",
            "db.runCommand({find: 'c'})",
            "show collections",
            "db.c.aggregate([{$out: 'd'}])",
            "db.c.aggregate([{$merge: {into: 'd'}}])",
            "db.c.find().explain()",
            "db.c.find().sort({a: 1}).sort({b: 1})",
            "db.c.find({}, {}, {sort: {b: 1}})",
            "db.c.find({}, {}, {sort: {b: 1}}).sort({a: 1})",
            "db.c.aggregate([]).sort({a: 1})",
            "db.c.aggregate({$match: {}})",
            "db.c.aggregate()",
            "db.c.find(); db.c.find()",
            "db.c.find(",
            "db.c.find().sort({a: 1}).limit(",
            "SELECT * FROM c",
        ] {
            assert_eq!(order_by(text), None, "{text}");
            assert_eq!(with_order_by(text, &[key("a", true)]), None, "{text}");
        }
    }

    #[test]
    fn a_sort_this_could_not_reprint_is_left_alone() {
        for text in [
            "db.c.find().sort({score: {$meta: 'textScore'}})",
            "db.c.find().sort({a: 'asc'})",
            "db.c.find().sort({a: 2})",
            "db.c.find().sort('a')",
        ] {
            assert_eq!(order_by(text), None, "{text}");
        }
        // Long and double ones are still one.
        assert_eq!(
            order_by("db.c.find().sort({a: NumberLong(-1), b: 1.0})"),
            Some(vec![key("a", false), key("b", true)])
        );
    }

    #[test]
    fn a_key_that_names_no_field_is_refused() {
        let text = "db.c.find()";
        // The positional key a duplicate column falls back to.
        assert_eq!(with_order_by(text, &[SortKey::new("2", true)]), None);
        assert_eq!(with_order_by(text, &[key("$where", true)]), None);
        assert_eq!(with_order_by(text, &[key("", true)]), None);
        // A path the user's own sort already named is theirs to keep.
        assert_eq!(
            sorted("db.c.find().sort({'a.b': 1})", &[key("a.b", false)]),
            r#"db.c.find().sort({"a.b": -1})"#
        );
    }

    #[test]
    fn every_sorted_statement_reads_back_and_classifies_as_a_read() {
        for text in [
            "db.c.find()",
            "db.c.find({a: {$gt: 1}}).sort({a: 1}).skip(5).limit(5)",
            "db.c.aggregate([{$match: {}}])",
        ] {
            let keys = [key("x", true), key("quote\"d", false)];
            let sorted = sorted(text, &keys);
            assert_eq!(order_by(&sorted), Some(keys.to_vec()), "{sorted}");
            assert_eq!(classify(&sorted), Verdict::READ, "{sorted}");
        }
    }

    #[test]
    fn a_preview_pages_with_skip_and_limit_and_counts_under_the_same_filter() {
        assert_eq!(
            find_preview("events", "", Some(100), 0),
            r#"db.getCollection("events").find({}).limit(100)"#
        );
        assert_eq!(
            find_preview("my \"odd\".coll", " {a: 1} ", Some(100), 200),
            r#"db.getCollection("my \"odd\".coll").find({a: 1}).skip(200).limit(100)"#
        );
        assert_eq!(
            find_preview("events", "", None, 0),
            r#"db.getCollection("events").find({})"#
        );
        assert_eq!(
            count_documents("events", ""),
            r#"db.getCollection("events").countDocuments({})"#
        );
        assert_eq!(
            count_documents("events", "{a: 1}"),
            r#"db.getCollection("events").countDocuments({a: 1})"#
        );
    }

    #[test]
    fn every_generated_statement_passes_the_gate_and_reads() {
        for statement in [
            find_preview("events", "", Some(100), 0),
            find_preview("system.views", "{a: {$gt: 1}}", Some(1), 5),
            find_preview("db", "{$or: [{a: 1}, {b: /x/i}]}", Some(500), 0),
            find_preview("events", "{a: 1}", None, 0),
            sorted(&find_preview("c", "", None, 0), &[key("a", false)]),
            sorted(
                &find_preview("c", "{a: 1}", Some(100), 300),
                &[key("a", false), key("b c", true)],
            ),
            count_documents("events", ""),
            count_documents("events", "{a: ObjectId('65a1b2c3d4e5f60718293a4b')}"),
        ] {
            assert!(is_generated_read(&statement), "{statement} was refused");
            assert_eq!(classify(&statement), Verdict::READ, "{statement}");
        }
    }

    #[test]
    fn the_gate_admits_nothing_the_builders_would_not_write() {
        for statement in [
            // Server-side JavaScript, at any depth.
            r#"db.getCollection("c").find({$where: "sleep(1000)"}).limit(100)"#,
            r#"db.getCollection("c").find({a: 1, $or: [{$where: "1"}]}).limit(100)"#,
            r#"db.getCollection("c").find({$expr: {$function: {body: "x", args: [], lang: "js"}}}).limit(100)"#,
            r#"db.getCollection("c").countDocuments({$expr: {$accumulator: {}}})"#,
            r#"db.getCollection("c").find({"\u0024where": "1"}).limit(100)"#,
            // A raw bar that was not one document, quoted into a string.
            r#"db.getCollection("c").find({"$and": ["{}).limit(1", {"a": 1}]}).limit(100)"#,
            r#"db.getCollection("c").find("{}").limit(100)"#,
            // A limit of zero is none to the server, which the builders
            // spell by writing no limit.
            r#"db.getCollection("c").find({}).limit(0)"#,
            r#"db.getCollection("c").find({}).maxTimeMS(0)"#,
            r#"db.getCollection("c").find({}).maxTimeMS(-1)"#,
            // Server-side JavaScript in projection, hint, or collation.
            r#"db.getCollection("c").find({}, {$where: "1"}).limit(100)"#,
            r#"db.getCollection("c").find({}, {x: {$function: {body: "x", args: [], lang: "js"}}}).limit(100)"#,
            r#"db.getCollection("c").find({}).hint({$where: "1"}).limit(100)"#,
            r#"db.getCollection("c").find({}).collation({locale: "en", $accumulator: {}}).limit(100)"#,
            // Non-document projection, 3rd arg, empty hint string, non-doc collation.
            r#"db.getCollection("c").find({}, "name").limit(100)"#,
            r#"db.getCollection("c").find({}, {a: 1}, {limit: 1}).limit(100)"#,
            r#"db.getCollection("c").find({}).hint("").limit(100)"#,
            r#"db.getCollection("c").find({}).hint(1).limit(100)"#,
            r#"db.getCollection("c").find({}).collation("en").limit(100)"#,
            // Duplicates and wrong cursor order.
            r#"db.getCollection("c").find({}).hint("a").hint("b").limit(100)"#,
            r#"db.getCollection("c").find({}).collation({locale: "en"}).hint("a").limit(100)"#,
            r#"db.getCollection("c").find({}).maxTimeMS(100).collation({locale: "en"}).limit(100)"#,
            r#"db.getCollection("c").find({}).skip(5).maxTimeMS(100).limit(100)"#,
            r#"db.getCollection("c").find({}).limit(100).maxTimeMS(1)"#,
            r#"db.getCollection("c").find({}).projection({a: 1}).limit(100)"#,
            r#"db.getCollection("c").find({}).comment("hi").limit(100)"#,
            r#"db.getCollection("c").find({}).limit(100).explain()"#,
            r#"db.getSiblingDB("admin").getCollection("c").find({}).limit(100)"#,
            r#"db.getCollection("c").find({}).skip(0).limit(100)"#,
            r#"db.getCollection("c").find({}).limit(100).skip(5)"#,
            r#"db.getCollection("c").find({}).limit(100).sort({"a": 1})"#,
            r#"db.getCollection("c").find({}).sort({a: 1}).limit(100)"#,
            r#"db.getCollection("c").find({}).sort({"a": 1}).sort({"b": 1}).limit(100)"#,
            r#"db.c.find({}).limit(100)"#,
            r#"db.getCollection('c').find({}).limit(100)"#,
            r#"db.getCollection("c").find({}).limit(100);"#,
            r#"db.getCollection("c").find({}).limit(100) // note"#,
            r#"db.getCollection("c").find({}).limit(100); db.getCollection("c").drop()"#,
            r#"db.getCollection("c").countDocuments({}, {limit: 1})"#,
            r#"db.getCollection("c").countDocuments({}).limit(1)"#,
            r#"db.getCollection("c").deleteMany({})"#,
            r#"db.getCollection("c").aggregate([{$out: "d"}])"#,
            r#"db.getCollection("c").findOne({})"#,
            r#"db.runCommand({find: "c"})"#,
            "SELECT * FROM c LIMIT 100",
            "",
        ] {
            assert!(!is_generated_read(statement), "{statement} passed the gate");
        }
    }

    fn filtered(filter: &str) -> String {
        find_preview("c", filter, Some(100), 0)
    }

    #[test]
    fn a_raw_bar_is_one_document_and_nothing_else() {
        for text in [
            "{}",
            " { a: 1 } ",
            "{a: {$in: [1, 2]}, 'b c': /x/i}",
            "{a: 1 /* note */}",
            "{_id: ObjectId('65a1b2c3d4e5f60718293a4b')}",
        ] {
            assert_eq!(raw_filter(text), text.trim(), "{text}");
            assert!(is_generated_read(&filtered(&raw_filter(text))), "{text}");
        }
        // Each of these would end the filter early or add to the statement;
        // as a string, each is refused where a document belongs.
        for text in [
            "{}).sort({\"a\": 1}",
            "{}).limit(1",
            "{}, {secret: 0}",
            "{}) ; db.c.drop(",
            "{}), db.c.drop({}",
            "{a: 1} // the rest",
            "{a: 1}\n.limit(1)",
            "a = 1",
            "[{a: 1}]",
            "'{}'",
            "{a: 1}}",
            "{a: 1",
            "db.c.drop()",
        ] {
            let quoted = raw_filter(text);
            assert_eq!(quoted, super::quoted(text.trim()), "{text}");
            assert!(!is_generated_read(&filtered(&quoted)), "{text} passed");
            let joined = joined(Conjunction::And, &quoted, r#"{"a": 1}"#);
            assert!(
                !is_generated_read(&filtered(&joined)),
                "{text} passed joined"
            );
        }
        // One document that runs JavaScript is still one document, and the
        // gate refuses it.
        for text in [
            "{$where: 'sleep(1000)'}",
            "{$expr: {$function: {body: 'x', args: [], lang: 'js'}}}",
        ] {
            assert_eq!(raw_filter(text), text);
            assert!(!is_generated_read(&filtered(text)), "{text} passed");
        }
    }

    #[test]
    fn bars_join_as_their_stack_reads() {
        let a = r#"{"a": {"$eq": 1}}"#;
        let b = r#"{"b": null}"#;
        let either = joined(Conjunction::Or, a, b);
        assert_eq!(either, r#"{"$or": [{"a": {"$eq": 1}}, {"b": null}]}"#);
        let both = joined(Conjunction::And, &either, "{c: 1}");
        assert_eq!(
            both,
            r#"{"$and": [{"$or": [{"a": {"$eq": 1}}, {"b": null}]}, {c: 1}]}"#
        );
        assert!(is_generated_read(&filtered(&both)), "{both}");
    }

    fn predicate(data_type: &str, operator: Operator, value: &str) -> String {
        filter_predicate("f", Some(data_type), operator, value)
            .unwrap_or_else(|| panic!("{operator:?} {value} was not applied"))
    }

    #[test]
    fn every_operator_is_spelled_as_mql_and_passes_the_gate() {
        let string = |operator, value| predicate("string", operator, value);
        assert_eq!(string(Operator::Equals, "ok"), r#"{"f": {"$eq": "ok"}}"#);
        assert_eq!(string(Operator::NotEquals, "ok"), r#"{"f": {"$ne": "ok"}}"#);
        assert_eq!(string(Operator::Greater, "ok"), r#"{"f": {"$gt": "ok"}}"#);
        assert_eq!(
            string(Operator::GreaterOrEqual, "ok"),
            r#"{"f": {"$gte": "ok"}}"#
        );
        assert_eq!(string(Operator::Less, "ok"), r#"{"f": {"$lt": "ok"}}"#);
        assert_eq!(
            string(Operator::LessOrEqual, "ok"),
            r#"{"f": {"$lte": "ok"}}"#
        );
        assert_eq!(string(Operator::IsNull, ""), r#"{"f": null}"#);
        assert_eq!(string(Operator::IsNotNull, ""), r#"{"f": {"$ne": null}}"#);
        assert_eq!(string(Operator::IsEmpty, ""), r#"{"f": {"$eq": ""}}"#);
        assert_eq!(string(Operator::IsNotEmpty, ""), r#"{"f": {"$ne": ""}}"#);
        assert_eq!(
            string(Operator::Contains, "a.b"),
            r#"{"f": {"$regex": "a\\.b"}}"#
        );
        assert_eq!(
            string(Operator::NotContains, "a"),
            r#"{"f": {"$not": {"$regex": "a"}}}"#
        );
        assert_eq!(
            string(Operator::StartsWith, "a"),
            r#"{"f": {"$regex": "^a"}}"#
        );
        assert_eq!(
            string(Operator::EndsWith, "a"),
            r#"{"f": {"$regex": "a$"}}"#
        );
        assert_eq!(
            string(Operator::Regex, "^a.b"),
            r#"{"f": {"$regex": "^a.b"}}"#
        );
        assert_eq!(
            string(Operator::InList, " a , b ,, c "),
            r#"{"f": {"$in": ["a", "b", "c"]}}"#
        );
        assert_eq!(
            string(Operator::NotInList, "a"),
            r#"{"f": {"$nin": ["a"]}}"#
        );
        assert_eq!(
            string(Operator::Between, "a .. b"),
            r#"{"f": {"$gte": "a", "$lte": "b"}}"#
        );
        assert_eq!(filter_predicate("f", None, Operator::InList, " , "), None);
        assert_eq!(filter_predicate("f", None, Operator::Between, "1.."), None);
        for operator in Operator::ALL {
            let value = match operator {
                Operator::Between => "1..9",
                Operator::InList | Operator::NotInList => "1, 2",
                _ => "1",
            };
            for data_type in ["string", "int | null", "objectId", "date", "mixed"] {
                let filter = predicate(data_type, operator, value);
                assert!(is_generated_read(&filtered(&filter)), "{filter}");
            }
        }
    }

    #[test]
    fn a_substring_matches_itself_and_not_a_pattern() {
        assert_eq!(
            regex_escaped(r"1+1=2? (a|b) [x]{2} ^$ \d."),
            r"1\+1=2\? \(a\|b\) \[x\]\{2\} \^\$ \\d\."
        );
        // The quoting is JSON's, so the escape's backslash survives as one.
        assert_eq!(
            predicate("string", Operator::Contains, r#"say "hi" \o/"#),
            r#"{"f": {"$regex": "say \"hi\" \\\\o/"}}"#
        );
    }

    #[test]
    fn a_value_is_written_as_its_fields_type() {
        let equals = |data_type, value| predicate(data_type, Operator::Equals, value);
        assert_eq!(equals("int", "42"), r#"{"f": {"$eq": 42}}"#);
        assert_eq!(equals("int | null", " -7 "), r#"{"f": {"$eq": -7}}"#);
        assert_eq!(
            equals("long", "4294967296"),
            r#"{"f": {"$eq": NumberLong("4294967296")}}"#
        );
        assert_eq!(equals("double", "2.5"), r#"{"f": {"$eq": 2.5}}"#);
        assert_eq!(equals("int | double", "1e21"), r#"{"f": {"$eq": 1e21}}"#);
        assert_eq!(
            equals("decimal", "125000.50"),
            r#"{"f": {"$eq": NumberDecimal("125000.50")}}"#
        );
        assert_eq!(
            equals("objectId", "65A1B2C3D4E5F60718293A4B"),
            r#"{"f": {"$eq": ObjectId("65a1b2c3d4e5f60718293a4b")}}"#
        );
        assert_eq!(
            equals("objectId", "ObjectId('65a1b2c3d4e5f60718293a4b')"),
            r#"{"f": {"$eq": ObjectId("65a1b2c3d4e5f60718293a4b")}}"#
        );
        assert_eq!(
            equals("date | null", "2024-01-15T09:30:00.123Z"),
            r#"{"f": {"$eq": ISODate("2024-01-15T09:30:00.123Z")}}"#
        );
        assert_eq!(equals("bool", "true"), r#"{"f": {"$eq": true}}"#);
        // Text the type cannot hold stays text, and so does every value of a
        // field whose type is mixed or unknown.
        assert_eq!(equals("int", "abc"), r#"{"f": {"$eq": "abc"}}"#);
        assert_eq!(equals("int", "NaN"), r#"{"f": {"$eq": "NaN"}}"#);
        assert_eq!(equals("objectId", "65a1"), r#"{"f": {"$eq": "65a1"}}"#);
        assert_eq!(equals("bool", "yes"), r#"{"f": {"$eq": "yes"}}"#);
        assert_eq!(equals("string", "42"), r#"{"f": {"$eq": "42"}}"#);
        assert_eq!(equals("string | int", "42"), r#"{"f": {"$eq": "42"}}"#);
        assert_eq!(
            filter_predicate("f", None, Operator::Equals, "42").as_deref(),
            Some(r#"{"f": {"$eq": "42"}}"#)
        );
        // Each one reads back as the type it was written as.
        for (data_type, value, read) in [
            ("int", "42", Value::Int32(42)),
            ("long", "4294967296", Value::Int64(4_294_967_296)),
            ("double", "2.5", Value::Double(2.5)),
            ("decimal", "1.10", Value::Decimal128("1.10".into())),
            ("date", "1970-01-02", Value::Date(86_400_000)),
            ("bool", "false", Value::Bool(false)),
        ] {
            let statement = filtered(&equals(data_type, value));
            let statements = parse(&statement).unwrap();
            let Target::Collection { call, .. } = &statements[0].target else {
                panic!("{statement}");
            };
            let Value::Document(fields) = &call.args[0].value else {
                panic!("{statement}");
            };
            assert_eq!(
                fields[0].1,
                Value::Document(vec![("$eq".into(), read)]),
                "{statement}"
            );
        }
    }

    #[test]
    fn a_field_a_filter_cannot_name_narrows_nothing() {
        // A dot is a path into a subdocument and a `$` an operator.
        for field in ["a.b", "$where", ""] {
            assert_eq!(filter_predicate(field, None, Operator::Equals, "1"), None);
        }
        assert_eq!(
            filter_predicate("say \"hi\"", None, Operator::IsNull, "").as_deref(),
            Some(r#"{"say \"hi\"": null}"#)
        );
    }

    #[test]
    fn find_options_default_matches_find_preview_byte_for_byte() {
        for (coll, filter, limit, offset) in [
            ("users", "", Some(100), 0),
            ("users", "{active: true}", Some(50), 25),
            ("my \"odd\".coll", "", None, 0),
            ("events", "{a: 1}", None, 5),
        ] {
            let a = find_preview(coll, filter, limit, offset);
            let b = find_preview_with_options(coll, filter, &FindOptions::default(), limit, offset);
            assert_eq!(a, b);
            assert!(is_generated_read(&b), "{b} refused");
        }
    }

    #[test]
    fn find_preview_with_options_emits_canonical_chain_and_passes_gate() {
        let options = FindOptions {
            projection: r#"{"name": 1, "email": 1}"#.into(),
            hint: r#""email_1""#.into(),
            collation: r#"{"locale": "en", "strength": 2}"#.into(),
            max_time_ms: Some(2500),
        };
        let preview = find_preview_with_options("users", "{active: true}", &options, Some(50), 10);
        assert_eq!(
            preview,
            r#"db.getCollection("users").find({active: true}, {"name": 1, "email": 1}).hint("email_1").collation({"locale": "en", "strength": 2}).maxTimeMS(2500).skip(10).limit(50)"#
        );
        assert!(is_generated_read(&preview), "{preview}");

        let with_sort = sorted(&preview, &[key("createdAt", false), key("name", true)]);
        assert_eq!(
            with_sort,
            r#"db.getCollection("users").find({active: true}, {"name": 1, "email": 1}).sort({"createdAt": -1, "name": 1}).hint("email_1").collation({"locale": "en", "strength": 2}).maxTimeMS(2500).skip(10).limit(50)"#
        );
        assert!(is_generated_read(&with_sort), "{with_sort}");

        // Document hint and skip without limit are also admitted.
        let doc_hint = FindOptions {
            hint: r#"{"email": 1}"#.into(),
            ..FindOptions::default()
        };
        let skip_only = find_preview_with_options("users", "", &doc_hint, None, 5);
        assert_eq!(
            skip_only,
            r#"db.getCollection("users").find({}).hint({"email": 1}).skip(5)"#
        );
        assert!(is_generated_read(&skip_only), "{skip_only}");
    }

    #[test]
    fn raw_document_validates_single_safe_object_literal() {
        assert_eq!(raw_document(" {name: 1} ").as_deref(), Some("{name: 1}"));
        assert_eq!(
            raw_document(r#"{"locale": "en", "strength": 2}"#).as_deref(),
            Some(r#"{"locale": "en", "strength": 2}"#)
        );
        for bad in [
            "",
            "   ",
            "{name: 1",
            "\"str\"",
            "[1, 2]",
            "{a: 1}, {b: 2}",
            "{a: 1}).drop(",
            "{a: 1} // trailing",
            "{$where: '1'}",
            "{x: {$function: {body: 'x', args: [], lang: 'js'}}}",
            "{$expr: {$accumulator: {}}}",
        ] {
            assert_eq!(raw_document(bad), None, "{bad} should be rejected");
        }
        assert!(contains_js_operator("{$where: '1'}"));
        assert!(!contains_js_operator("{name: 1}"));
        assert!(!contains_js_operator("{broken"));
    }

    #[test]
    fn raw_hint_handles_documents_quoted_strings_and_bare_index_names() {
        assert_eq!(raw_hint("{email: 1}").as_deref(), Some("{email: 1}"));
        assert_eq!(raw_hint(r#""email_1""#).as_deref(), Some(r#""email_1""#));
        assert_eq!(raw_hint("'email_1'").as_deref(), Some(r#""email_1""#));
        assert_eq!(raw_hint("email_1").as_deref(), Some(r#""email_1""#));
        assert_eq!(raw_hint("_id_").as_deref(), Some(r#""_id_""#));
        for bad in [
            "",
            "  ",
            "\"\"",
            "''",
            "{email: 1",
            "\"unclosed",
            "{$where: '1'}",
            "email_1).drop()",
            "email_1; db.c.drop()",
            "[1, 2]",
            "123",
        ] {
            assert_eq!(raw_hint(bad), None, "{bad} should be rejected");
        }
    }

    #[test]
    fn collation_presets_and_projection_helpers_produce_valid_options() {
        for (label, doc) in collation_presets() {
            if doc.is_empty() {
                assert_eq!(*label, "Default");
            } else {
                assert_eq!(raw_document(doc).as_deref(), Some(*doc), "{label}");
                let opts = FindOptions {
                    collation: (*doc).to_owned(),
                    ..FindOptions::default()
                };
                let query = find_preview_with_options("c", "", &opts, Some(10), 0);
                assert!(is_generated_read(&query), "{label}: {query}");
            }
        }
        assert_eq!(projection_document(true, &[]), "");
        assert_eq!(
            projection_document(true, &["name".into(), "email".into()]),
            r#"{"name": 1, "email": 1}"#
        );
        assert_eq!(
            projection_document(false, &["secret".into()]),
            r#"{"secret": 0}"#
        );
        assert_eq!(
            projection_fields(r#"{"name": 1, "email": 1}"#),
            Some((true, vec!["name".into(), "email".into()]))
        );
        assert_eq!(
            projection_fields(r#"{"secret": 0}"#),
            Some((false, vec!["secret".into()]))
        );
        assert_eq!(projection_fields(""), Some((true, vec![])));
        assert_eq!(projection_fields(r#"{"name": 1, "_id": 0}"#), None);
        assert_eq!(
            projection_entries(r#"{"name": 1, "_id": 0}"#),
            Some(vec![("name".into(), true), ("_id".into(), false)])
        );
    }

    #[test]
    fn mongo_specific_filter_operators_emit_expected_mql_and_pass_gate() {
        assert_eq!(
            filter_predicate("bio", None, Operator::Exists, "").as_deref(),
            Some(r#"{"bio": {"$exists": true}}"#)
        );
        assert_eq!(
            filter_predicate("bio", None, Operator::NotExists, "").as_deref(),
            Some(r#"{"bio": {"$exists": false}}"#)
        );
        assert_eq!(
            filter_predicate("age", None, Operator::BsonType, " int ").as_deref(),
            Some(r#"{"age": {"$type": "int"}}"#)
        );
        assert_eq!(
            filter_predicate("age", None, Operator::BsonType, "  "),
            None
        );
        assert_eq!(
            filter_predicate("tags", None, Operator::ArraySize, "3").as_deref(),
            Some(r#"{"tags": {"$size": 3}}"#)
        );
        assert_eq!(
            filter_predicate("tags", None, Operator::ArraySize, "0").as_deref(),
            Some(r#"{"tags": {"$size": 0}}"#)
        );
        assert_eq!(
            filter_predicate("tags", None, Operator::ArraySize, "-1"),
            None
        );
        assert_eq!(
            filter_predicate("tags", None, Operator::ArraySize, "abc"),
            None
        );
        for (op, val) in [
            (Operator::Exists, ""),
            (Operator::NotExists, ""),
            (Operator::BsonType, "objectId"),
            (Operator::ArraySize, "2"),
        ] {
            let pred = filter_predicate("f", None, op, val).unwrap();
            assert!(is_generated_read(&filtered(&pred)), "{pred}");
        }
    }
}
