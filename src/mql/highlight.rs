//! Syntax highlighting and editing rules for MongoDB query syntax (`mql`).
//!
//! Uses `tree-sitter-javascript` (already pinned for `mql.rs`) with an
//! MQL-specific highlight query so `$`-prefixed operators, BSON constructors,
//! `db` receivers, and collection/cursor methods stand out from plain JS.

use std::sync::Once;

use gpui::App;
use gpui_component::highlighter::{GrammarConfig, LanguageRegistry};
use gpui_component::input::{
    AutoClosingPair, BracketPair, SyntaxContext, language_config::LanguageConfig,
    set_language_config,
};

/// The grammar name registered with `gpui-component`'s `LanguageRegistry`.
pub(crate) const LANGUAGE_NAME: &str = "mql";

/// Tree-sitter highlight query for mongosh / MQL over `tree-sitter-javascript`.
///
/// Patterns are ordered most-specific first: `gpui-component`'s highlighter
/// keeps the first capture when two patterns produce identical byte ranges.
/// Every capture name belongs to `HIGHLIGHT_NAMES` in `gpui-component`.
pub(crate) const MQL_HIGHLIGHTS_QUERY: &str = r#"
; Quoted MongoDB $ operators as object keys: {"$eq": 1}, {'$in': [1, 2]}
(pair
  key: (string) @keyword
  (#match? @keyword "^[\"']\\$[a-zA-Z_][a-zA-Z0-9_]*[\"']$"))

; Unquoted MongoDB $ operators as object keys: {$gt: 5}, {$match: {}}
(pair
  key: (property_identifier) @keyword
  (#match? @keyword "^\\$[a-zA-Z_][a-zA-Z0-9_]*$"))

; Regular quoted object keys (field names)
(pair
  key: (string) @property)

; Database receiver
((identifier) @variable.special
  (#eq? @variable.special "db"))

; BSON and mongosh constructors (called, constructed with `new`, or referenced)
(call_expression
  function: (identifier) @constructor
  (#match? @constructor "^(ObjectId|ISODate|Date|NumberInt|NumberLong|NumberDecimal|Decimal128|BinData|Binary|UUID|Timestamp|MinKey|MaxKey|RegExp|Code|Long|Int32|Double)$"))

(new_expression
  constructor: (identifier) @constructor
  (#match? @constructor "^(ObjectId|ISODate|Date|NumberInt|NumberLong|NumberDecimal|Decimal128|BinData|Binary|UUID|Timestamp|MinKey|MaxKey|RegExp|Code|Long|Int32|Double)$"))

((identifier) @constructor
  (#match? @constructor "^(ObjectId|ISODate|Date|NumberInt|NumberLong|NumberDecimal|Decimal128|BinData|Binary|UUID|Timestamp|MinKey|MaxKey|RegExp|Code|Long|Int32|Double)$"))

; Standalone/unquoted $-prefixed operators (e.g. while typing {$gt)
((property_identifier) @keyword
  (#match? @keyword "^\\$[a-zA-Z_][a-zA-Z0-9_]*$"))

((shorthand_property_identifier) @keyword
  (#match? @keyword "^\\$[a-zA-Z_][a-zA-Z0-9_]*$"))

((identifier) @operator
  (#match? @operator "^\\$[a-zA-Z_][a-zA-Z0-9_]*$"))

; Collection, cursor, and database method calls
(call_expression
  function: (member_expression
    property: (property_identifier) @function))

(call_expression
  function: (identifier) @function)

; Properties and variables
(property_identifier) @property
(shorthand_property_identifier) @property
(shorthand_property_identifier_pattern) @property
(private_property_identifier) @property

((identifier) @type
  (#match? @type "^[A-Z]"))

(identifier) @variable

; Literals
[
  (true)
  (false)
] @boolean

[
  (null)
  (undefined)
] @constant

(comment) @comment

(escape_sequence) @string.escape

[
  (string)
  (template_string)
] @string

(regex) @string.regex
(number) @number

; Punctuation
[
  ";"
  "."
  ","
  ":"
] @punctuation.delimiter

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

; Operators
(binary_expression
  operator: "/" @operator)

[
  "-"
  "+"
  "*"
  "%"
  "="
  "=="
  "==="
  "!="
  "!=="
  "<"
  "<="
  ">"
  ">="
  "!"
  "&&"
  "||"
  "?"
  "=>"
] @operator

; Keywords
[
  "new"
  "const"
  "let"
  "var"
  "function"
  "return"
  "if"
  "else"
  "for"
  "while"
  "in"
  "of"
  "typeof"
  "instanceof"
  "delete"
  "void"
] @keyword
"#;

static REGISTERED: Once = Once::new();

/// Register the `"mql"` syntax grammar in `gpui-component`'s global
/// `LanguageRegistry`. Safe to call multiple times from startup, lazy UI paths,
/// or tests.
pub(crate) fn register() {
    REGISTERED.call_once(|| {
        let config = GrammarConfig::new(
            LANGUAGE_NAME,
            tree_sitter_javascript::LANGUAGE.into(),
            vec![],
            MQL_HIGHLIGHTS_QUERY,
            "",
            "",
        );
        LanguageRegistry::singleton().register(LANGUAGE_NAME, &config);
    });
}

/// Editing rules (auto-closing pairs and structural brackets) for `"mql"`.
pub(crate) fn language_config() -> LanguageConfig {
    let brackets = [
        BracketPair::new("{", "}"),
        BracketPair::new("[", "]"),
        BracketPair::new("(", ")"),
    ];
    let pairs = [
        AutoClosingPair::new("{", "}"),
        AutoClosingPair::new("[", "]"),
        AutoClosingPair::new("(", ")"),
        AutoClosingPair::new("\"", "\""),
        AutoClosingPair::new("'", "'"),
    ]
    .into_iter()
    .map(|pair| pair.not_in([SyntaxContext::String, SyntaxContext::Comment]));
    LanguageConfig::default()
        .brackets(brackets)
        .auto_closing_pairs(pairs)
        .auto_close_before(";:.,=}])>")
}

/// Register both the `"mql"` grammar and its editor `LanguageConfig`.
pub(crate) fn register_editing(cx: &mut App) {
    register();
    set_language_config(LANGUAGE_NAME, language_config(), cx);
}

#[cfg(test)]
mod tests {
    use gpui::hsla;
    use gpui_component::highlighter::{HighlightTheme, SyntaxHighlighter};
    use gpui_component::input::Rope;

    use super::*;

    fn test_theme() -> HighlightTheme {
        serde_json::from_value(serde_json::json!({
            "name": "mql-test",
            "appearance": "dark",
            "style": {
                "syntax": {
                    "keyword": { "color": "#ff0000" },
                    "operator": { "color": "#ff5500" },
                    "constructor": { "color": "#00ff00" },
                    "type": { "color": "#00cc66" },
                    "variable.special": { "color": "#0000ff" },
                    "function": { "color": "#ffff00" },
                    "property": { "color": "#00ffff" },
                    "string": { "color": "#ff00ff" },
                    "string.regex": { "color": "#aa00ff" },
                    "number": { "color": "#ffaa00" },
                    "boolean": { "color": "#00aaff" },
                    "constant": { "color": "#8888ff" },
                    "comment": { "color": "#666666" },
                    "punctuation.bracket": { "color": "#cccccc" },
                    "punctuation.delimiter": { "color": "#aaaaaa" }
                }
            }
        }))
        .expect("test theme must deserialize")
    }

    fn style_at(source: &str, needle: &str) -> Option<gpui::HighlightStyle> {
        register();
        let theme = test_theme();
        let mut highlighter = SyntaxHighlighter::new(LANGUAGE_NAME);
        highlighter.update(None, &Rope::from_str(source), None);
        let start = source.find(needle).expect("needle must exist in source");
        let end = start + needle.len();
        let styles = highlighter.styles(&(0..source.len()), &theme);
        styles
            .into_iter()
            .filter(|(range, _)| range.start <= start && range.end >= end)
            .map(|(_, style)| style)
            .next_back()
    }

    #[test]
    fn mql_highlight_query_compiles() {
        let language: tree_sitter::Language = tree_sitter_javascript::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, MQL_HIGHLIGHTS_QUERY);
        assert!(query.is_ok(), "query failed to compile: {:?}", query.err());
    }

    #[test]
    fn register_installs_mql_grammar_with_tree_sitter() {
        register();
        let config = LanguageRegistry::singleton()
            .language(LANGUAGE_NAME)
            .expect("mql grammar must be registered");
        assert!(config.has_grammar());
        assert_eq!(config.name.as_ref(), LANGUAGE_NAME);
    }

    #[test]
    fn highlights_operators_constructors_receivers_methods_and_literals() {
        let theme = test_theme();
        let source = r#"// query recent active users
db.users.find({
  status: "active",
  age: { $gt: 21, "$lte": 65, '$ne': 30 },
  _id: ObjectId("507f1f77bcf86cd799439011"),
  createdAt: ISODate("2025-01-01T00:00:00Z"),
  name: /^ali/i,
  active: true,
  deletedAt: null
}).sort({ age: -1 }).limit(10)"#;

        assert_eq!(
            style_at(source, "// query recent active users").and_then(|s| s.color),
            theme.style.syntax.style("comment").and_then(|s| s.color),
            "comment"
        );
        assert_eq!(
            style_at(source, "db").and_then(|s| s.color),
            theme
                .style
                .syntax
                .style("variable.special")
                .and_then(|s| s.color),
            "db receiver"
        );
        assert_eq!(
            style_at(source, "find").and_then(|s| s.color),
            theme.style.syntax.style("function").and_then(|s| s.color),
            "collection method"
        );
        assert_eq!(
            style_at(source, "sort").and_then(|s| s.color),
            theme.style.syntax.style("function").and_then(|s| s.color),
            "cursor method"
        );
        assert_eq!(
            style_at(source, "$gt").and_then(|s| s.color),
            theme.style.syntax.style("keyword").and_then(|s| s.color),
            "unquoted $ operator"
        );
        assert_eq!(
            style_at(source, "\"$lte\"").and_then(|s| s.color),
            theme.style.syntax.style("keyword").and_then(|s| s.color),
            "double-quoted $ operator"
        );
        assert_eq!(
            style_at(source, "'$ne'").and_then(|s| s.color),
            theme.style.syntax.style("keyword").and_then(|s| s.color),
            "single-quoted $ operator"
        );
        assert_eq!(
            style_at(source, "ObjectId").and_then(|s| s.color),
            theme
                .style
                .syntax
                .style("constructor")
                .and_then(|s| s.color),
            "ObjectId constructor"
        );
        assert_eq!(
            style_at(source, "ISODate").and_then(|s| s.color),
            theme
                .style
                .syntax
                .style("constructor")
                .and_then(|s| s.color),
            "ISODate constructor"
        );
        assert_eq!(
            style_at(source, "\"active\"").and_then(|s| s.color),
            theme.style.syntax.style("string").and_then(|s| s.color),
            "string literal"
        );
        assert_eq!(
            style_at(source, "/^ali/i").and_then(|s| s.color),
            theme
                .style
                .syntax
                .style("string.regex")
                .and_then(|s| s.color),
            "regex literal"
        );
        assert_eq!(
            style_at(source, "21").and_then(|s| s.color),
            theme.style.syntax.style("number").and_then(|s| s.color),
            "number literal"
        );
        assert_eq!(
            style_at(source, "true").and_then(|s| s.color),
            theme.style.syntax.style("boolean").and_then(|s| s.color),
            "boolean literal"
        );
        assert_eq!(
            style_at(source, "null").and_then(|s| s.color),
            theme.style.syntax.style("constant").and_then(|s| s.color),
            "null literal"
        );
        assert_eq!(
            style_at(source, "status").and_then(|s| s.color),
            theme.style.syntax.style("property").and_then(|s| s.color),
            "field property"
        );
        // Distinct colors for operator vs regular string vs property
        assert_ne!(
            style_at(source, "\"$lte\"").and_then(|s| s.color),
            style_at(source, "\"active\"").and_then(|s| s.color)
        );
        assert_ne!(
            style_at(source, "$gt").and_then(|s| s.color),
            style_at(source, "status").and_then(|s| s.color)
        );
        let _ = hsla(0.0, 0.0, 0.0, 1.0);
    }

    #[test]
    fn language_config_has_expected_pairs() {
        let cfg = language_config();
        assert_eq!(cfg.brackets.len(), 3);
        let pairs = cfg.auto_closing_pairs.expect("auto-closing pairs");
        assert_eq!(pairs.len(), 5);
        for (open, close) in [("{", "}"), ("[", "]"), ("(", ")"), ("\"", "\""), ("'", "'")] {
            assert!(
                pairs
                    .iter()
                    .any(|p| p.open.as_ref() == open && p.close.as_ref() == close),
                "missing pair {open}{close}"
            );
        }
    }
}
