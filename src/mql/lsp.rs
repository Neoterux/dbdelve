//! In-process MongoDB Language Server (`mql::lsp`).
//!
//! Pure Rust, zero external processes, zero driver types: combines `mql::read`,
//! `tree-sitter-javascript`, the loaded [`Catalog`], and sampled
//! [`ColumnCache`] structures to provide:
//! - Rich documentation metadata for operators, pipeline stages, expressions,
//!   update operators, BSON constructors, methods, collation options, and BSON
//!   `$type` names.
//! - Live diagnostics for full buffers and query fragments (parse errors,
//!   unknown `$` operators with suggestions, unknown collections/fields, and
//!   safety warnings).
//! - Context-aware completion detection (`completion_context`).
//! - `HoverProvider` and `CodeActionProvider` implementations for
//!   `gpui-component`'s `EditorState`.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use gpui::{App, Entity, Result, SharedString, Task, Window};
use gpui_base::input::{Diagnostic, DiagnosticSeverity};
use gpui_component::input::{
    CodeActionProvider, EditorState, HoverProvider, Position, Rope, RopeExt,
};
use lsp_types::{
    CodeAction, CodeActionKind, Hover, HoverContents, MarkupContent, MarkupKind, TextEdit, Uri,
    WorkspaceEdit,
};
use tree_sitter::{Node, Parser};

use super::{CursorMethod, Method, Target, Value, read};
use crate::completion::{ColumnCache, ColumnState, Described};
use crate::db::{Catalog, RelationKind};

/// Documentation metadata for an MQL symbol (operator, stage, constructor,
/// method, collation option, or BSON type).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DocEntry {
    pub(crate) name: &'static str,
    pub(crate) category: &'static str,
    pub(crate) signature: &'static str,
    pub(crate) description: &'static str,
    pub(crate) example: &'static str,
}

impl DocEntry {
    pub(crate) fn markdown(&self) -> String {
        let mut out = format!(
            "**`{}`** — *{}*\n\n```\n{}\n```\n\n{}",
            self.name, self.category, self.signature, self.description
        );
        if !self.example.is_empty() {
            out.push_str(&format!("\n\nExample:\n```\n{}\n```", self.example));
        }
        out
    }
}

/// Method metadata including connection mode requirement note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MethodDoc {
    pub(crate) name: &'static str,
    pub(crate) signature: &'static str,
    pub(crate) mode: &'static str,
    pub(crate) description: &'static str,
    pub(crate) example: &'static str,
}

impl MethodDoc {
    pub(crate) fn markdown(&self) -> String {
        format!(
            "**`{}`** — *Mode: {}*\n\n```\n{}\n```\n\n{}\n\nExample:\n```\n{}\n```",
            self.name, self.mode, self.signature, self.description, self.example
        )
    }
}

/// Query, comparison, logical, element, array, evaluation, and geospatial operators.
pub(crate) const QUERY_OPERATORS: &[DocEntry] = &[
    DocEntry {
        name: "$eq",
        category: "Comparison",
        signature: "{ <field>: { $eq: <value> } }",
        description: "Matches values that are equal to a specified value.",
        example: "{ status: { $eq: \"active\" } }",
    },
    DocEntry {
        name: "$ne",
        category: "Comparison",
        signature: "{ <field>: { $ne: <value> } }",
        description: "Matches all values that are not equal to a specified value.",
        example: "{ status: { $ne: \"archived\" } }",
    },
    DocEntry {
        name: "$gt",
        category: "Comparison",
        signature: "{ <field>: { $gt: <value> } }",
        description: "Matches values that are strictly greater than a specified value.",
        example: "{ age: { $gt: 21 } }",
    },
    DocEntry {
        name: "$gte",
        category: "Comparison",
        signature: "{ <field>: { $gte: <value> } }",
        description: "Matches values that are greater than or equal to a specified value.",
        example: "{ createdAt: { $gte: ISODate(\"2025-01-01T00:00:00Z\") } }",
    },
    DocEntry {
        name: "$lt",
        category: "Comparison",
        signature: "{ <field>: { $lt: <value> } }",
        description: "Matches values that are strictly less than a specified value.",
        example: "{ price: { $lt: 100 } }",
    },
    DocEntry {
        name: "$lte",
        category: "Comparison",
        signature: "{ <field>: { $lte: <value> } }",
        description: "Matches values that are less than or equal to a specified value.",
        example: "{ score: { $lte: 50 } }",
    },
    DocEntry {
        name: "$in",
        category: "Comparison",
        signature: "{ <field>: { $in: [<value1>, <value2>, ...] } }",
        description: "Matches any of the values specified in an array.",
        example: "{ role: { $in: [\"admin\", \"editor\"] } }",
    },
    DocEntry {
        name: "$nin",
        category: "Comparison",
        signature: "{ <field>: { $nin: [<value1>, <value2>, ...] } }",
        description: "Matches none of the values specified in an array (including missing fields).",
        example: "{ status: { $nin: [\"deleted\", \"banned\"] } }",
    },
    DocEntry {
        name: "$and",
        category: "Logical",
        signature: "{ $and: [ { <expr1> }, { <expr2> }, ... ] }",
        description: "Joins query clauses with a logical AND; returns documents matching all clauses.",
        example: "{ $and: [ { active: true }, { age: { $gte: 18 } } ] }",
    },
    DocEntry {
        name: "$or",
        category: "Logical",
        signature: "{ $or: [ { <expr1> }, { <expr2> }, ... ] }",
        description: "Joins query clauses with a logical OR; returns documents matching at least one clause.",
        example: "{ $or: [ { status: \"open\" }, { priority: \"high\" } ] }",
    },
    DocEntry {
        name: "$nor",
        category: "Logical",
        signature: "{ $nor: [ { <expr1> }, { <expr2> }, ... ] }",
        description: "Joins query clauses with a logical NOR; returns documents failing all clauses.",
        example: "{ $nor: [ { archived: true }, { deleted: true } ] }",
    },
    DocEntry {
        name: "$not",
        category: "Logical",
        signature: "{ <field>: { $not: { <operator-expression> } } }",
        description: "Inverts the effect of a query expression and matches documents that do not match.",
        example: "{ price: { $not: { $gt: 50 } } }",
    },
    DocEntry {
        name: "$exists",
        category: "Element",
        signature: "{ <field>: { $exists: <boolean> } }",
        description: "Matches documents that contain (or do not contain) the specified field.",
        example: "{ deletedAt: { $exists: false } }",
    },
    DocEntry {
        name: "$type",
        category: "Element",
        signature: "{ <field>: { $type: <BSON type | [types]> } }",
        description: "Selects documents if a field is of the specified BSON type name or numeric code.",
        example: "{ price: { $type: \"decimal\" } }",
    },
    DocEntry {
        name: "$regex",
        category: "Evaluation",
        signature: "{ <field>: { $regex: /pattern/, $options: '<options>' } }",
        description: "Provides regular expression capabilities for pattern matching strings in queries.",
        example: "{ email: { $regex: \"@example\\\\.com$\", $options: \"i\" } }",
    },
    DocEntry {
        name: "$options",
        category: "Evaluation",
        signature: "{ <field>: { $regex: \"pattern\", $options: \"imsx\" } }",
        description: "Regex flags used alongside `$regex` (`i` case-insensitive, `m` multiline, `s` dotall, `x` extended).",
        example: "{ name: { $regex: \"^ali\", $options: \"i\" } }",
    },
    DocEntry {
        name: "$expr",
        category: "Evaluation",
        signature: "{ $expr: { <aggregation expression> } }",
        description: "Allows the use of aggregation expressions within the query language (e.g. comparing two fields).",
        example: "{ $expr: { $gt: [\"$spent\", \"$budget\"] } }",
    },
    DocEntry {
        name: "$mod",
        category: "Evaluation",
        signature: "{ <field>: { $mod: [ <divisor>, <remainder> ] } }",
        description: "Matches documents where the value of a field divided by a divisor has the specified remainder.",
        example: "{ qty: { $mod: [4, 0] } }",
    },
    DocEntry {
        name: "$text",
        category: "Evaluation",
        signature: "{ $text: { $search: <string>, $language?: <string>, $caseSensitive?: <bool> } }",
        description: "Performs a text search on the content of fields indexed with a text index.",
        example: "{ $text: { $search: \"coffee shop\" } }",
    },
    DocEntry {
        name: "$search",
        category: "Evaluation",
        signature: "{ $text: { $search: \"<terms>\" } }",
        description: "Search string for `$text` queries (or Atlas Search stage in `aggregate`).",
        example: "{ $text: { $search: \"mongodb\" } }",
    },
    DocEntry {
        name: "$language",
        category: "Evaluation",
        signature: "$language: \"<iso-code>\"",
        description: "Language for stop words and stemming in a `$text` query.",
        example: "{ $text: { $search: \"cafe\", $language: \"es\" } }",
    },
    DocEntry {
        name: "$caseSensitive",
        category: "Evaluation",
        signature: "$caseSensitive: <boolean>",
        description: "Enables or disables case sensitivity in a `$text` search.",
        example: "{ $text: { $search: \"MongoDB\", $caseSensitive: true } }",
    },
    DocEntry {
        name: "$diacriticSensitive",
        category: "Evaluation",
        signature: "$diacriticSensitive: <boolean>",
        description: "Enables or disables diacritic sensitivity in a `$text` search.",
        example: "{ $text: { $search: \"café\", $diacriticSensitive: true } }",
    },
    DocEntry {
        name: "$jsonSchema",
        category: "Evaluation",
        signature: "{ $jsonSchema: <JSON Schema object> }",
        description: "Matches documents that satisfy the given JSON Schema.",
        example: "{ $jsonSchema: { required: [\"email\"] } }",
    },
    DocEntry {
        name: "$where",
        category: "Evaluation (Server JS)",
        signature: "{ $where: <string | JavaScript function> }",
        description: "Matches documents that satisfy a server-side JavaScript expression. Requires Full mode; prefer `$expr`.",
        example: "{ $where: \"this.credits > this.debits\" }",
    },
    DocEntry {
        name: "$all",
        category: "Array",
        signature: "{ <field>: { $all: [ <value1>, <value2>, ... ] } }",
        description: "Matches arrays that contain all elements specified in the query.",
        example: "{ tags: { $all: [\"rust\", \"db\"] } }",
    },
    DocEntry {
        name: "$elemMatch",
        category: "Array",
        signature: "{ <field>: { $elemMatch: { <query1>, <query2>, ... } } }",
        description: "Matches documents containing an array field with at least one element matching all criteria.",
        example: "{ items: { $elemMatch: { sku: \"A1\", qty: { $gte: 2 } } } }",
    },
    DocEntry {
        name: "$size",
        category: "Array",
        signature: "{ <field>: { $size: <number> } }",
        description: "Matches any array with the exact number of elements specified.",
        example: "{ tags: { $size: 3 } }",
    },
    DocEntry {
        name: "$bitsAllClear",
        category: "Bitwise",
        signature: "{ <field>: { $bitsAllClear: <bitmask | [positions]> } }",
        description: "Matches numeric or BinData values in which all specified bit positions are 0.",
        example: "{ flags: { $bitsAllClear: [1, 5] } }",
    },
    DocEntry {
        name: "$bitsAllSet",
        category: "Bitwise",
        signature: "{ <field>: { $bitsAllSet: <bitmask | [positions]> } }",
        description: "Matches numeric or BinData values in which all specified bit positions are 1.",
        example: "{ flags: { $bitsAllSet: [0, 2] } }",
    },
    DocEntry {
        name: "$bitsAnyClear",
        category: "Bitwise",
        signature: "{ <field>: { $bitsAnyClear: <bitmask | [positions]> } }",
        description: "Matches numeric or BinData values in which any specified bit position is 0.",
        example: "{ flags: { $bitsAnyClear: [1, 5] } }",
    },
    DocEntry {
        name: "$bitsAnySet",
        category: "Bitwise",
        signature: "{ <field>: { $bitsAnySet: <bitmask | [positions]> } }",
        description: "Matches numeric or BinData values in which any specified bit position is 1.",
        example: "{ flags: { $bitsAnySet: [0, 2] } }",
    },
    DocEntry {
        name: "$geoWithin",
        category: "Geospatial",
        signature: "{ <location>: { $geoWithin: { $geometry: <GeoJSON> } } }",
        description: "Selects geometries entirely within a bounding GeoJSON geometry or legacy shape.",
        example: "{ loc: { $geoWithin: { $centerSphere: [[-73.97, 40.77], 0.01] } } }",
    },
    DocEntry {
        name: "$geoIntersects",
        category: "Geospatial",
        signature: "{ <location>: { $geoIntersects: { $geometry: <GeoJSON> } } }",
        description: "Selects geometries that intersect with a GeoJSON geometry.",
        example: "{ area: { $geoIntersects: { $geometry: { type: \"Point\", coordinates: [0, 0] } } } }",
    },
    DocEntry {
        name: "$near",
        category: "Geospatial",
        signature: "{ <location>: { $near: { $geometry: <Point>, $maxDistance?: <meters> } } }",
        description: "Returns geospatial objects sorted from nearest to farthest from a point.",
        example: "{ loc: { $near: { $geometry: { type: \"Point\", coordinates: [-73.9, 40.7] }, $maxDistance: 1000 } } }",
    },
    DocEntry {
        name: "$nearSphere",
        category: "Geospatial",
        signature: "{ <location>: { $nearSphere: { $geometry: <Point>, $maxDistance?: <meters> } } }",
        description: "Returns geospatial objects near a point on a spherical surface.",
        example: "{ loc: { $nearSphere: { $geometry: { type: \"Point\", coordinates: [-73.9, 40.7] }, $maxDistance: 500 } } }",
    },
    DocEntry {
        name: "$geometry",
        category: "Geospatial",
        signature: "$geometry: { type: \"Point\" | \"Polygon\" | ..., coordinates: [...] }",
        description: "Specifies a GeoJSON object for geospatial query operators.",
        example: "{ $geometry: { type: \"Point\", coordinates: [-73.97, 40.77] } }",
    },
    DocEntry {
        name: "$maxDistance",
        category: "Geospatial",
        signature: "$maxDistance: <number>",
        description: "Limits `$near` / `$nearSphere` results to documents within the specified distance (meters for GeoJSON).",
        example: "$maxDistance: 5000",
    },
    DocEntry {
        name: "$minDistance",
        category: "Geospatial",
        signature: "$minDistance: <number>",
        description: "Limits `$near` / `$nearSphere` results to documents at least the specified distance away.",
        example: "$minDistance: 100",
    },
    DocEntry {
        name: "$box",
        category: "Geospatial",
        signature: "$box: [ [ <lowerLeftX>, <lowerLeftY> ], [ <upperRightX>, <upperRightY> ] ]",
        description: "Specifies a rectangle for legacy `$geoWithin` queries.",
        example: "{ $geoWithin: { $box: [[0, 0], [10, 10]] } }",
    },
    DocEntry {
        name: "$polygon",
        category: "Geospatial",
        signature: "$polygon: [ [ <x1>, <y1> ], [ <x2>, <y2> ], [ <x3>, <y3> ] ]",
        description: "Specifies a polygon for legacy `$geoWithin` queries.",
        example: "{ $geoWithin: { $polygon: [[0, 0], [3, 6], [6, 0]] } }",
    },
    DocEntry {
        name: "$center",
        category: "Geospatial",
        signature: "$center: [ [ <x>, <y> ], <radius> ]",
        description: "Specifies a circle on a flat coordinate plane for `$geoWithin`.",
        example: "{ $geoWithin: { $center: [[-74, 40.74], 10] } }",
    },
    DocEntry {
        name: "$centerSphere",
        category: "Geospatial",
        signature: "$centerSphere: [ [ <lng>, <lat> ], <radiusInRadians> ]",
        description: "Specifies a circle on a sphere for `$geoWithin`.",
        example: "{ $geoWithin: { $centerSphere: [[-88, 30], 0.002] } }",
    },
    DocEntry {
        name: "$comment",
        category: "Query Modifier",
        signature: "{ $comment: <string> }",
        description: "Adds a comment to a query predicate for profiling and server logs.",
        example: "{ status: \"open\", $comment: \"dashboard-load\" }",
    },
    DocEntry {
        name: "$meta",
        category: "Projection / Sort",
        signature: "{ <field>: { $meta: \"textScore\" | \"indexKey\" } }",
        description: "Projects or sorts by query metadata such as text search relevance score.",
        example: "{ score: { $meta: \"textScore\" } }",
    },
    DocEntry {
        name: "$slice",
        category: "Projection / Array",
        signature: "{ <arrayField>: { $slice: <n> | [<skip>, <limit>] } }",
        description: "Controls the number of array elements returned in a projection (or kept in `$push`).",
        example: "{ comments: { $slice: 5 } }",
    },
    DocEntry {
        name: "$natural",
        category: "Sort / Hint",
        signature: "{ $natural: 1 | -1 }",
        description: "Forces a collection scan in forward (`1`) or reverse (`-1`) natural storage order.",
        example: ".sort({ $natural: -1 })",
    },
];

/// Aggregation pipeline stages.
pub(crate) const PIPELINE_STAGES: &[DocEntry] = &[
    DocEntry {
        name: "$match",
        category: "Pipeline Stage",
        signature: "{ $match: { <query> } }",
        description: "Filters the document stream to allow only matching documents to pass to the next stage.",
        example: "{ $match: { status: \"paid\", total: { $gte: 100 } } }",
    },
    DocEntry {
        name: "$group",
        category: "Pipeline Stage",
        signature: "{ $group: { _id: <expression>, <field>: { <accumulator>: <expr> } } }",
        description: "Groups input documents by the specified `_id` expression and applies accumulator expressions.",
        example: "{ $group: { _id: \"$status\", count: { $sum: 1 }, revenue: { $sum: \"$total\" } } }",
    },
    DocEntry {
        name: "$project",
        category: "Pipeline Stage",
        signature: "{ $project: { <field>: 1 | 0 | <expression> } }",
        description: "Reshapes each document in the stream by adding, excluding, or computing fields.",
        example: "{ $project: { _id: 0, email: 1, fullName: { $concat: [\"$first\", \" \", \"$last\"] } } }",
    },
    DocEntry {
        name: "$sort",
        category: "Pipeline Stage",
        signature: "{ $sort: { <field1>: 1 | -1, ... } }",
        description: "Reorders all input documents by the specified sort key(s) (`1` ascending, `-1` descending).",
        example: "{ $sort: { createdAt: -1 } }",
    },
    DocEntry {
        name: "$limit",
        category: "Pipeline Stage",
        signature: "{ $limit: <positive integer> }",
        description: "Passes at most the first `n` documents unmodified to the next stage.",
        example: "{ $limit: 25 }",
    },
    DocEntry {
        name: "$skip",
        category: "Pipeline Stage",
        signature: "{ $skip: <non-negative integer> }",
        description: "Skips over the specified number of documents and passes the remaining documents.",
        example: "{ $skip: 50 }",
    },
    DocEntry {
        name: "$unwind",
        category: "Pipeline Stage",
        signature: "{ $unwind: \"$<arrayField>\" | { path: \"$<arrayField>\", preserveNullAndEmptyArrays?: true } }",
        description: "Deconstructs an array field from input documents to output one document per element.",
        example: "{ $unwind: { path: \"$items\", preserveNullAndEmptyArrays: true } }",
    },
    DocEntry {
        name: "$lookup",
        category: "Pipeline Stage",
        signature: "{ $lookup: { from: <col>, localField: <f>, foreignField: <f>, as: <output> } }",
        description: "Performs a left outer join to another collection in the same database.",
        example: "{ $lookup: { from: \"orders\", localField: \"_id\", foreignField: \"userId\", as: \"orders\" } }",
    },
    DocEntry {
        name: "$addFields",
        category: "Pipeline Stage",
        signature: "{ $addFields: { <newField>: <expression>, ... } }",
        description: "Adds new fields to documents while keeping all existing fields.",
        example: "{ $addFields: { totalWithTax: { $multiply: [\"$total\", 1.1] } } }",
    },
    DocEntry {
        name: "$set",
        category: "Pipeline Stage / Update",
        signature: "{ $set: { <field>: <expression>, ... } }",
        description: "Alias for `$addFields` in aggregation pipelines; sets field values in update operations.",
        example: "{ $set: { updatedAt: ISODate(\"2025-01-01T00:00:00Z\") } }",
    },
    DocEntry {
        name: "$unset",
        category: "Pipeline Stage / Update",
        signature: "{ $unset: \"<field>\" | [\"<f1>\", \"<f2>\"] }",
        description: "Removes/excludes fields from documents in a pipeline (or deletes fields in an update).",
        example: "{ $unset: [\"passwordHash\", \"internalNotes\"] }",
    },
    DocEntry {
        name: "$count",
        category: "Pipeline Stage",
        signature: "{ $count: \"<outputFieldName>\" }",
        description: "Passes a document to the next stage containing the count of documents input to this stage.",
        example: "{ $count: \"matchingUsers\" }",
    },
    DocEntry {
        name: "$facet",
        category: "Pipeline Stage",
        signature: "{ $facet: { <output1>: [ <stage1>, ... ], <output2>: [ ... ] } }",
        description: "Processes multiple independent aggregation pipelines within a single stage on the same input.",
        example: "{ $facet: { total: [{ $count: \"n\" }], page: [{ $limit: 20 }] } }",
    },
    DocEntry {
        name: "$replaceRoot",
        category: "Pipeline Stage",
        signature: "{ $replaceRoot: { newRoot: <replacementDocument> } }",
        description: "Replaces the input document with the specified embedded document.",
        example: "{ $replaceRoot: { newRoot: \"$profile\" } }",
    },
    DocEntry {
        name: "$replaceWith",
        category: "Pipeline Stage",
        signature: "{ $replaceWith: <replacementDocument> }",
        description: "Replaces the input document with the specified document (shorthand for `$replaceRoot`).",
        example: "{ $replaceWith: \"$profile\" }",
    },
    DocEntry {
        name: "$sample",
        category: "Pipeline Stage",
        signature: "{ $sample: { size: <positive integer> } }",
        description: "Randomly selects the specified number of documents from its input.",
        example: "{ $sample: { size: 10 } }",
    },
    DocEntry {
        name: "$bucket",
        category: "Pipeline Stage",
        signature: "{ $bucket: { groupBy: <expr>, boundaries: [...], default?: <lit>, output?: {...} } }",
        description: "Categorizes incoming documents into groups (buckets) based on specified boundaries.",
        example: "{ $bucket: { groupBy: \"$age\", boundaries: [0, 18, 65, 120], default: \"Other\" } }",
    },
    DocEntry {
        name: "$bucketAuto",
        category: "Pipeline Stage",
        signature: "{ $bucketAuto: { groupBy: <expr>, buckets: <n>, output?: {...} } }",
        description: "Categorizes incoming documents into a specified number of evenly distributed buckets.",
        example: "{ $bucketAuto: { groupBy: \"$price\", buckets: 5 } }",
    },
    DocEntry {
        name: "$sortByCount",
        category: "Pipeline Stage",
        signature: "{ $sortByCount: <expression> }",
        description: "Groups incoming documents by an expression and sorts groups by descending count.",
        example: "{ $sortByCount: \"$category\" }",
    },
    DocEntry {
        name: "$unionWith",
        category: "Pipeline Stage",
        signature: "{ $unionWith: { coll: \"<collection>\", pipeline?: [...] } }",
        description: "Combines results from two collections into a single result set.",
        example: "{ $unionWith: { coll: \"archived_orders\" } }",
    },
    DocEntry {
        name: "$out",
        category: "Pipeline Stage (Write — Full)",
        signature: "{ $out: \"<collection>\" | { db: \"<db>\", coll: \"<col>\" } }",
        description: "Writes pipeline results to a collection, REPLACING any existing collection with that name.",
        example: "{ $out: \"daily_summary\" }",
    },
    DocEntry {
        name: "$merge",
        category: "Pipeline Stage (Write)",
        signature: "{ $merge: { into: \"<col>\", on?: \"_id\", whenMatched?: \"merge\", whenNotMatched?: \"insert\" } }",
        description: "Writes pipeline results into a collection incrementally without dropping existing documents.",
        example: "{ $merge: { into: \"totals\", on: \"_id\", whenMatched: \"merge\" } }",
    },
    DocEntry {
        name: "$graphLookup",
        category: "Pipeline Stage",
        signature: "{ $graphLookup: { from: <col>, startWith: <expr>, connectFromField: <f>, connectToField: <f>, as: <out> } }",
        description: "Performs a recursive search on a collection to traverse graph/tree relationships.",
        example: "{ $graphLookup: { from: \"employees\", startWith: \"$managerId\", connectFromField: \"managerId\", connectToField: \"_id\", as: \"chain\" } }",
    },
    DocEntry {
        name: "$redact",
        category: "Pipeline Stage",
        signature: "{ $redact: <expression> }",
        description: "Restricts document contents based on information stored in the documents themselves.",
        example: "{ $redact: { $cond: { if: { $eq: [\"$level\", 1] }, then: \"$$DESCEND\", else: \"$$PRUNE\" } } }",
    },
    DocEntry {
        name: "$geoNear",
        category: "Pipeline Stage",
        signature: "{ $geoNear: { near: <Point>, distanceField: <field>, spherical?: true } }",
        description: "Outputs documents in order of nearest to farthest from a specified point (must be the first stage).",
        example: "{ $geoNear: { near: { type: \"Point\", coordinates: [-73.9, 40.7] }, distanceField: \"dist\", spherical: true } }",
    },
    DocEntry {
        name: "$indexStats",
        category: "Pipeline Stage",
        signature: "{ $indexStats: {} }",
        description: "Returns usage statistics regarding each index for the collection.",
        example: "{ $indexStats: {} }",
    },
    DocEntry {
        name: "$collStats",
        category: "Pipeline Stage",
        signature: "{ $collStats: { latencyStats?: {}, storageStats?: {}, count?: {} } }",
        description: "Returns statistics regarding a collection or view.",
        example: "{ $collStats: { storageStats: {} } }",
    },
    DocEntry {
        name: "$densify",
        category: "Pipeline Stage",
        signature: "{ $densify: { field: <f>, range: { step: <n>, bounds: \"full\" } } }",
        description: "Creates new documents in a sequence where certain values in a field are missing.",
        example: "{ $densify: { field: \"ts\", range: { step: 1, unit: \"hour\", bounds: \"full\" } } }",
    },
    DocEntry {
        name: "$fill",
        category: "Pipeline Stage",
        signature: "{ $fill: { output: { <field>: { value: <expr> | method: \"linear\" | \"locf\" } } } }",
        description: "Populates `null` and missing field values within documents.",
        example: "{ $fill: { output: { price: { method: \"locf\" } } } }",
    },
    DocEntry {
        name: "$setWindowFields",
        category: "Pipeline Stage",
        signature: "{ $setWindowFields: { partitionBy?: <expr>, sortBy: {...}, output: {...} } }",
        description: "Performs window function calculations over partitions of documents.",
        example: "{ $setWindowFields: { partitionBy: \"$state\", sortBy: { date: 1 }, output: { runningTotal: { $sum: \"$sales\" } } } }",
    },
    DocEntry {
        name: "$documents",
        category: "Pipeline Stage",
        signature: "{ $documents: [ <doc1>, <doc2>, ... ] }",
        description: "Returns literal documents from input expressions as the start of a pipeline.",
        example: "{ $documents: [ { x: 1 }, { x: 2 } ] }",
    },
    DocEntry {
        name: "$vectorSearch",
        category: "Pipeline Stage",
        signature: "{ $vectorSearch: { index: <name>, path: <field>, queryVector: [...], numCandidates: <n>, limit: <k> } }",
        description: "Performs an ANN/ENN vector similarity search on an Atlas Vector Search index.",
        example: "{ $vectorSearch: { index: \"vec_idx\", path: \"embedding\", queryVector: [0.1, 0.2], numCandidates: 100, limit: 10 } }",
    },
    DocEntry {
        name: "$planCacheStats",
        category: "Pipeline Stage",
        signature: "{ $planCacheStats: {} }",
        description: "Returns plan cache information for a collection.",
        example: "{ $planCacheStats: {} }",
    },
];

/// Aggregation expression and accumulator operators.
pub(crate) const AGG_EXPRESSIONS: &[DocEntry] = &[
    DocEntry {
        name: "$sum",
        category: "Accumulator",
        signature: "{ $sum: <expression> }",
        description: "Calculates and returns the collective sum of numeric values.",
        example: "{ total: { $sum: \"$amount\" } }",
    },
    DocEntry {
        name: "$avg",
        category: "Accumulator",
        signature: "{ $avg: <expression> }",
        description: "Returns the average of numerical values, ignoring non-numeric values.",
        example: "{ avgScore: { $avg: \"$score\" } }",
    },
    DocEntry {
        name: "$min",
        category: "Accumulator / Update",
        signature: "{ $min: <expression> }",
        description: "Returns the minimum value in an aggregation group, or updates a field if smaller.",
        example: "{ lowestPrice: { $min: \"$price\" } }",
    },
    DocEntry {
        name: "$max",
        category: "Accumulator / Update",
        signature: "{ $max: <expression> }",
        description: "Returns the maximum value in an aggregation group, or updates a field if larger.",
        example: "{ highestPrice: { $max: \"$price\" } }",
    },
    DocEntry {
        name: "$first",
        category: "Accumulator",
        signature: "{ $first: <expression> }",
        description: "Returns the value from the first document for each group (meaningful after `$sort`).",
        example: "{ firstOrder: { $first: \"$createdAt\" } }",
    },
    DocEntry {
        name: "$last",
        category: "Accumulator",
        signature: "{ $last: <expression> }",
        description: "Returns the value from the last document for each group.",
        example: "{ latestOrder: { $last: \"$createdAt\" } }",
    },
    DocEntry {
        name: "$push",
        category: "Accumulator / Update",
        signature: "{ $push: <expression> }",
        description: "Returns an array of expression values for each group (or appends to an array in updates).",
        example: "{ items: { $push: \"$sku\" } }",
    },
    DocEntry {
        name: "$addToSet",
        category: "Accumulator / Update",
        signature: "{ $addToSet: <expression> }",
        description: "Returns an array of unique expression values for each group (or inserts uniquely in updates).",
        example: "{ uniqueTags: { $addToSet: \"$tag\" } }",
    },
    DocEntry {
        name: "$cond",
        category: "Conditional",
        signature: "{ $cond: { if: <boolExpr>, then: <trueCase>, else: <falseCase> } }",
        description: "Evaluates a boolean expression and returns one of two specified return expressions.",
        example: "{ $cond: { if: { $gte: [\"$qty\", 10] }, then: \"bulk\", else: \"single\" } }",
    },
    DocEntry {
        name: "$ifNull",
        category: "Conditional",
        signature: "{ $ifNull: [ <expr>, <replacement> ] }",
        description: "Evaluates an expression and returns its value if non-null/present, otherwise the replacement.",
        example: "{ $ifNull: [\"$nickname\", \"$name\"] }",
    },
    DocEntry {
        name: "$switch",
        category: "Conditional",
        signature: "{ $switch: { branches: [ { case: <expr>, then: <expr> } ], default: <expr> } }",
        description: "Evaluates a series of case expressions and returns the result of the first matching branch.",
        example: "{ $switch: { branches: [{ case: { $gt: [\"$s\", 90] }, then: \"A\" }], default: \"B\" } }",
    },
    DocEntry {
        name: "$concat",
        category: "String Expression",
        signature: "{ $concat: [ <expr1>, <expr2>, ... ] }",
        description: "Concatenates strings and returns the concatenated string.",
        example: "{ $concat: [\"$firstName\", \" \", \"$lastName\"] }",
    },
    DocEntry {
        name: "$split",
        category: "String Expression",
        signature: "{ $split: [ <stringExpr>, <delimiter> ] }",
        description: "Divides a string into an array of substrings based on a delimiter.",
        example: "{ $split: [\"$email\", \"@\"] }",
    },
    DocEntry {
        name: "$toLower",
        category: "String Expression",
        signature: "{ $toLower: <expression> }",
        description: "Converts a string to lowercase.",
        example: "{ $toLower: \"$email\" }",
    },
    DocEntry {
        name: "$toUpper",
        category: "String Expression",
        signature: "{ $toUpper: <expression> }",
        description: "Converts a string to uppercase.",
        example: "{ $toUpper: \"$countryCode\" }",
    },
    DocEntry {
        name: "$trim",
        category: "String Expression",
        signature: "{ $trim: { input: <string>, chars?: <string> } }",
        description: "Removes whitespace or specified characters from the beginning and end of a string.",
        example: "{ $trim: { input: \"$name\" } }",
    },
    DocEntry {
        name: "$toString",
        category: "Type Conversion",
        signature: "{ $toString: <expression> }",
        description: "Converts a value to a string.",
        example: "{ $toString: \"$_id\" }",
    },
    DocEntry {
        name: "$toInt",
        category: "Type Conversion",
        signature: "{ $toInt: <expression> }",
        description: "Converts a value to a 32-bit integer.",
        example: "{ $toInt: \"$port\" }",
    },
    DocEntry {
        name: "$toLong",
        category: "Type Conversion",
        signature: "{ $toLong: <expression> }",
        description: "Converts a value to a 64-bit integer.",
        example: "{ $toLong: \"$count\" }",
    },
    DocEntry {
        name: "$toDouble",
        category: "Type Conversion",
        signature: "{ $toDouble: <expression> }",
        description: "Converts a value to a double.",
        example: "{ $toDouble: \"$rate\" }",
    },
    DocEntry {
        name: "$toDecimal",
        category: "Type Conversion",
        signature: "{ $toDecimal: <expression> }",
        description: "Converts a value to a Decimal128.",
        example: "{ $toDecimal: \"$amount\" }",
    },
    DocEntry {
        name: "$toBool",
        category: "Type Conversion",
        signature: "{ $toBool: <expression> }",
        description: "Converts a value to a boolean.",
        example: "{ $toBool: \"$enabled\" }",
    },
    DocEntry {
        name: "$toDate",
        category: "Type Conversion",
        signature: "{ $toDate: <expression> }",
        description: "Converts a value to a Date.",
        example: "{ $toDate: \"$timestamp\" }",
    },
    DocEntry {
        name: "$toObjectId",
        category: "Type Conversion",
        signature: "{ $toObjectId: <expression> }",
        description: "Converts a 24-hex-character string to an ObjectId.",
        example: "{ $toObjectId: \"$userIdStr\" }",
    },
    DocEntry {
        name: "$convert",
        category: "Type Conversion",
        signature: "{ $convert: { input: <expr>, to: <type>, onError?: <expr>, onNull?: <expr> } }",
        description: "Converts a value to a specified type with fallback handling for errors and nulls.",
        example: "{ $convert: { input: \"$qty\", to: \"int\", onError: 0 } }",
    },
    DocEntry {
        name: "$dateToString",
        category: "Date Expression",
        signature: "{ $dateToString: { date: <dateExpr>, format?: \"%Y-%m-%d\", timezone?: <tz> } }",
        description: "Formats a date object as a string according to a format specification.",
        example: "{ $dateToString: { format: \"%Y-%m-%d\", date: \"$createdAt\" } }",
    },
    DocEntry {
        name: "$dateFromString",
        category: "Date Expression",
        signature: "{ $dateFromString: { dateString: <expr>, format?: <fmt>, timezone?: <tz> } }",
        description: "Parses a date/time string into a BSON Date object.",
        example: "{ $dateFromString: { dateString: \"$dateStr\" } }",
    },
    DocEntry {
        name: "$dateAdd",
        category: "Date Expression",
        signature: "{ $dateAdd: { startDate: <expr>, unit: \"day\" | \"hour\" | ..., amount: <int> } }",
        description: "Increments a Date object by a specified number of time units.",
        example: "{ $dateAdd: { startDate: \"$createdAt\", unit: \"day\", amount: 7 } }",
    },
    DocEntry {
        name: "$dateSubtract",
        category: "Date Expression",
        signature: "{ $dateSubtract: { startDate: <expr>, unit: \"day\" | ..., amount: <int> } }",
        description: "Decrements a Date object by a specified number of time units.",
        example: "{ $dateSubtract: { startDate: \"$dueDate\", unit: \"hour\", amount: 24 } }",
    },
    DocEntry {
        name: "$dateDiff",
        category: "Date Expression",
        signature: "{ $dateDiff: { startDate: <expr>, endDate: <expr>, unit: \"day\" | ... } }",
        description: "Returns the elapsed time between two dates in the specified unit.",
        example: "{ $dateDiff: { startDate: \"$createdAt\", endDate: \"$closedAt\", unit: \"day\" } }",
    },
    DocEntry {
        name: "$dateTrunc",
        category: "Date Expression",
        signature: "{ $dateTrunc: { date: <expr>, unit: \"day\" | \"month\" | ... } }",
        description: "Truncates a date value to the start of a specified time unit.",
        example: "{ $dateTrunc: { date: \"$createdAt\", unit: \"month\" } }",
    },
    DocEntry {
        name: "$year",
        category: "Date Expression",
        signature: "{ $year: <dateExpression> }",
        description: "Returns the year portion of a date as an integer.",
        example: "{ $year: \"$createdAt\" }",
    },
    DocEntry {
        name: "$month",
        category: "Date Expression",
        signature: "{ $month: <dateExpression> }",
        description: "Returns the month of a date as a number between 1 and 12.",
        example: "{ $month: \"$createdAt\" }",
    },
    DocEntry {
        name: "$dayOfMonth",
        category: "Date Expression",
        signature: "{ $dayOfMonth: <dateExpression> }",
        description: "Returns the day of the month for a date as a number between 1 and 31.",
        example: "{ $dayOfMonth: \"$createdAt\" }",
    },
    DocEntry {
        name: "$filter",
        category: "Array Expression",
        signature: "{ $filter: { input: <array>, as?: <var>, cond: <expr> } }",
        description: "Selects a subset of an array to return based on the specified condition.",
        example: "{ $filter: { input: \"$items\", as: \"item\", cond: { $gt: [\"$$item.price\", 10] } } }",
    },
    DocEntry {
        name: "$map",
        category: "Array Expression",
        signature: "{ $map: { input: <array>, as?: <var>, in: <expr> } }",
        description: "Applies an expression to each element in an array and returns an array with the results.",
        example: "{ $map: { input: \"$prices\", as: \"p\", in: { $multiply: [\"$$p\", 1.1] } } }",
    },
    DocEntry {
        name: "$reduce",
        category: "Array Expression",
        signature: "{ $reduce: { input: <array>, initialValue: <expr>, in: <expr> } }",
        description: "Applies an expression to each element in an array and combines them into a single value.",
        example: "{ $reduce: { input: \"$nums\", initialValue: 0, in: { $add: [\"$$value\", \"$$this\"] } } }",
    },
    DocEntry {
        name: "$arrayElemAt",
        category: "Array Expression",
        signature: "{ $arrayElemAt: [ <array>, <idx> ] }",
        description: "Returns the element at the specified array index (supports negative indices).",
        example: "{ $arrayElemAt: [\"$tags\", 0] }",
    },
    DocEntry {
        name: "$concatArrays",
        category: "Array Expression",
        signature: "{ $concatArrays: [ <array1>, <array2>, ... ] }",
        description: "Concatenates arrays to return the concatenated array.",
        example: "{ $concatArrays: [\"$primaryTags\", \"$extraTags\"] }",
    },
    DocEntry {
        name: "$add",
        category: "Arithmetic",
        signature: "{ $add: [ <expr1>, <expr2>, ... ] }",
        description: "Adds numbers together or adds milliseconds to a Date.",
        example: "{ $add: [\"$subtotal\", \"$shipping\"] }",
    },
    DocEntry {
        name: "$subtract",
        category: "Arithmetic",
        signature: "{ $subtract: [ <expr1>, <expr2> ] }",
        description: "Subtracts two numbers or two dates.",
        example: "{ $subtract: [\"$total\", \"$discount\"] }",
    },
    DocEntry {
        name: "$multiply",
        category: "Arithmetic",
        signature: "{ $multiply: [ <expr1>, <expr2>, ... ] }",
        description: "Multiplies numbers together and returns the result.",
        example: "{ $multiply: [\"$price\", \"$qty\"] }",
    },
    DocEntry {
        name: "$divide",
        category: "Arithmetic",
        signature: "{ $divide: [ <dividend>, <divisor> ] }",
        description: "Divides one number by another and returns the result.",
        example: "{ $divide: [\"$total\", \"$count\"] }",
    },
    DocEntry {
        name: "$abs",
        category: "Arithmetic",
        signature: "{ $abs: <number> }",
        description: "Returns the absolute value of a number.",
        example: "{ $abs: \"$delta\" }",
    },
    DocEntry {
        name: "$round",
        category: "Arithmetic",
        signature: "{ $round: [ <number>, <place> ] }",
        description: "Rounds a number to a whole integer or to a specified decimal place.",
        example: "{ $round: [\"$avg\", 2] }",
    },
    DocEntry {
        name: "$literal",
        category: "Expression",
        signature: "{ $literal: <value> }",
        description: "Returns a value without parsing expressions or field paths inside it.",
        example: "{ $literal: \"$notAFieldPath\" }",
    },
    DocEntry {
        name: "$let",
        category: "Expression",
        signature: "{ $let: { vars: { <var1>: <expr1> }, in: <expr> } }",
        description: "Binds variables for use in the specified `in` expression.",
        example: "{ $let: { vars: { total: { $add: [\"$a\", \"$b\"] } }, in: { $multiply: [\"$$total\", 2] } } }",
    },
    DocEntry {
        name: "$mergeObjects",
        category: "Object Expression",
        signature: "{ $mergeObjects: [ <doc1>, <doc2>, ... ] }",
        description: "Combines multiple documents into a single document.",
        example: "{ $mergeObjects: [\"$defaults\", \"$overrides\"] }",
    },
    DocEntry {
        name: "$objectToArray",
        category: "Object Expression",
        signature: "{ $objectToArray: <object> }",
        description: "Converts a document into an array of `{ k, v }` key-value pairs.",
        example: "{ $objectToArray: \"$metadata\" }",
    },
    DocEntry {
        name: "$arrayToObject",
        category: "Object Expression",
        signature: "{ $arrayToObject: <array> }",
        description: "Converts an array of `{ k, v }` documents or `[k, v]` pairs into a single document.",
        example: "{ $arrayToObject: \"$pairs\" }",
    },
    DocEntry {
        name: "$function",
        category: "Custom JS (Full)",
        signature: "{ $function: { body: <string>, args: [...], lang: \"js\" } }",
        description: "Defines a custom server-side JavaScript aggregation function. Requires Full mode.",
        example: "{ $function: { body: \"function(x) { return x * 2; }\", args: [\"$n\"], lang: \"js\" } }",
    },
    DocEntry {
        name: "$accumulator",
        category: "Custom JS (Full)",
        signature: "{ $accumulator: { init, accumulate, merge, finalize?, lang: \"js\" } }",
        description: "Defines a custom server-side JavaScript accumulator operator. Requires Full mode.",
        example: "{ $accumulator: { init: \"function(){return 0}\", accumulate: \"function(s,v){return s+v}\", accumulateArgs: [\"$n\"], merge: \"function(a,b){return a+b}\", lang: \"js\" } }",
    },
];

/// Update operators.
pub(crate) const UPDATE_OPERATORS: &[DocEntry] = &[
    DocEntry {
        name: "$set",
        category: "Update — Field",
        signature: "{ $set: { <field>: <value>, ... } }",
        description: "Replaces the value of a field with the specified value, creating the field if absent.",
        example: "{ $set: { status: \"active\", updatedAt: ISODate(\"2025-01-01T00:00:00Z\") } }",
    },
    DocEntry {
        name: "$unset",
        category: "Update — Field",
        signature: "{ $unset: { <field>: \"\", ... } }",
        description: "Deletes a particular field from the document.",
        example: "{ $unset: { tempToken: \"\" } }",
    },
    DocEntry {
        name: "$inc",
        category: "Update — Field",
        signature: "{ $inc: { <field>: <amount>, ... } }",
        description: "Increments a field by a specified numeric amount (positive or negative).",
        example: "{ $inc: { loginCount: 1, balance: -10 } }",
    },
    DocEntry {
        name: "$mul",
        category: "Update — Field",
        signature: "{ $mul: { <field>: <number>, ... } }",
        description: "Multiplies the value of a field by the specified number.",
        example: "{ $mul: { price: 1.05 } }",
    },
    DocEntry {
        name: "$min",
        category: "Update — Field",
        signature: "{ $min: { <field>: <value>, ... } }",
        description: "Updates the field if the specified value is less than the current value.",
        example: "{ $min: { lowScore: 150 } }",
    },
    DocEntry {
        name: "$max",
        category: "Update — Field",
        signature: "{ $max: { <field>: <value>, ... } }",
        description: "Updates the field if the specified value is greater than the current value.",
        example: "{ $max: { highScore: 950 } }",
    },
    DocEntry {
        name: "$rename",
        category: "Update — Field",
        signature: "{ $rename: { <oldName>: \"<newName>\", ... } }",
        description: "Renames a field in the document.",
        example: "{ $rename: { nmae: \"name\" } }",
    },
    DocEntry {
        name: "$setOnInsert",
        category: "Update — Field",
        signature: "{ $setOnInsert: { <field>: <value>, ... } }",
        description: "Sets field values only when an update with `upsert: true` inserts a new document.",
        example: "{ $setOnInsert: { createdAt: ISODate(\"2025-01-01T00:00:00Z\") } }",
    },
    DocEntry {
        name: "$currentDate",
        category: "Update — Field",
        signature: "{ $currentDate: { <field>: true | { $type: \"date\" | \"timestamp\" } } }",
        description: "Sets the value of a field to the current date (Date or Timestamp).",
        example: "{ $currentDate: { lastModified: true } }",
    },
    DocEntry {
        name: "$bit",
        category: "Update — Bitwise",
        signature: "{ $bit: { <field>: { and | or | xor: <int> } } }",
        description: "Performs bitwise `and`, `or`, and `xor` updates of integer values.",
        example: "{ $bit: { flags: { or: 4 } } }",
    },
    DocEntry {
        name: "$push",
        category: "Update — Array",
        signature: "{ $push: { <field>: <value> | { $each: [...] } } }",
        description: "Appends a specified value (or multiple values with `$each`) to an array.",
        example: "{ $push: { tags: \"featured\" } }",
    },
    DocEntry {
        name: "$pull",
        category: "Update — Array",
        signature: "{ $pull: { <field>: <value | condition> } }",
        description: "Removes from an existing array all instances of values that match a condition.",
        example: "{ $pull: { tags: \"deprecated\" } }",
    },
    DocEntry {
        name: "$pullAll",
        category: "Update — Array",
        signature: "{ $pullAll: { <field>: [ <v1>, <v2>, ... ] } }",
        description: "Removes all matching values listed in the array from an existing array.",
        example: "{ $pullAll: { scores: [0, 5] } }",
    },
    DocEntry {
        name: "$addToSet",
        category: "Update — Array",
        signature: "{ $addToSet: { <field>: <value> | { $each: [...] } } }",
        description: "Adds a value to an array unless the value is already present.",
        example: "{ $addToSet: { roles: \"reviewer\" } }",
    },
    DocEntry {
        name: "$pop",
        category: "Update — Array",
        signature: "{ $pop: { <field>: -1 | 1 } }",
        description: "Removes the first (`-1`) or last (`1`) element of an array.",
        example: "{ $pop: { queue: -1 } }",
    },
    DocEntry {
        name: "$each",
        category: "Update — Modifier",
        signature: "{ $push | $addToSet: { <field>: { $each: [ <v1>, ... ] } } }",
        description: "Modifies `$push` and `$addToSet` to append multiple items for array updates.",
        example: "{ $push: { tags: { $each: [\"a\", \"b\"] } } }",
    },
    DocEntry {
        name: "$position",
        category: "Update — Modifier",
        signature: "{ $push: { <field>: { $each: [...], $position: <index> } } }",
        description: "Specifies the location in the array at which `$push` inserts elements.",
        example: "{ $push: { items: { $each: [\"first\"], $position: 0 } } }",
    },
    DocEntry {
        name: "$slice",
        category: "Update — Modifier",
        signature: "{ $push: { <field>: { $each: [...], $slice: <number> } } }",
        description: "Limits the size of an updated array when used with `$push` and `$each`.",
        example: "{ $push: { recent: { $each: [\"x\"], $slice: -10 } } }",
    },
    DocEntry {
        name: "$sort",
        category: "Update — Modifier",
        signature: "{ $push: { <field>: { $each: [...], $sort: 1 | -1 | { <field>: 1 } } } }",
        description: "Orders the elements of an array during a `$push` operation.",
        example: "{ $push: { scores: { $each: [80, 90], $sort: -1 } } }",
    },
];

/// Extended JSON keys accepted as valid `$`-prefixed object keys without
/// raising unknown-operator warnings.
const EXTJSON_OPERATORS: &[&str] = &[
    "$oid",
    "$date",
    "$numberInt",
    "$numberLong",
    "$numberDouble",
    "$numberDecimal",
    "$binary",
    "$timestamp",
    "$regularExpression",
    "$minKey",
    "$maxKey",
    "$code",
    "$scope",
    "$uuid",
    "$undefined",
    "$ref",
    "$id",
    "$db",
];

/// Additional valid aggregation expression operators recognized by diagnostics
/// beyond the primary completion list.
const EXTRA_KNOWN_OPERATORS: &[&str] = &[
    "$top",
    "$bottom",
    "$topN",
    "$bottomN",
    "$firstN",
    "$lastN",
    "$minN",
    "$maxN",
    "$stdDevPop",
    "$stdDevSamp",
    "$substr",
    "$substrBytes",
    "$substrCP",
    "$ltrim",
    "$rtrim",
    "$strLenBytes",
    "$strLenCP",
    "$strcasecmp",
    "$indexOfBytes",
    "$indexOfCP",
    "$regexMatch",
    "$regexFind",
    "$regexFindAll",
    "$replaceOne",
    "$replaceAll",
    "$hour",
    "$minute",
    "$second",
    "$millisecond",
    "$dayOfWeek",
    "$dayOfYear",
    "$isoDayOfWeek",
    "$isoWeek",
    "$isoWeekYear",
    "$week",
    "$dateFromParts",
    "$dateToParts",
    "$indexOfArray",
    "$isArray",
    "$reverseArray",
    "$sortArray",
    "$zip",
    "$range",
    "$in",
    "$ceil",
    "$floor",
    "$pow",
    "$sqrt",
    "$ln",
    "$log",
    "$log10",
    "$exp",
    "$trunc",
    "$cmp",
    "$getField",
    "$setField",
    "$unsetField",
    "$isNumber",
    "$rand",
    "$sampleRate",
    "$setEquals",
    "$setIntersection",
    "$setUnion",
    "$setDifference",
    "$setIsSubset",
    "$anyElementTrue",
    "$allElementsTrue",
    "$rank",
    "$denseRank",
    "$documentNumber",
    "$shift",
    "$linearFill",
    "$locf",
    "$expMovingAvg",
    "$integral",
    "$derivative",
    "$covariancePop",
    "$covarianceSamp",
    "$median",
    "$percentile",
    "$currentOp",
    "$listSessions",
    "$listLocalSessions",
    "$shardedDataDistribution",
    "$changeStream",
    "$changeStreamSplitLargeEvent",
    "$case",
    "$then",
    "$default",
    "$isolated",
    "$positional",
];

/// BSON and mongosh constructors.
pub(crate) const BSON_CONSTRUCTORS: &[DocEntry] = &[
    DocEntry {
        name: "ObjectId",
        category: "BSON Constructor",
        signature: "ObjectId(hex24?: string)",
        description: "Constructs a 12-byte BSON ObjectId from a 24-character hex string, or generates a new one when called with no arguments.",
        example: "ObjectId(\"507f1f77bcf86cd799439011\")",
    },
    DocEntry {
        name: "ISODate",
        category: "BSON Constructor",
        signature: "ISODate(isoString?: string)",
        description: "Constructs a UTC BSON Date from an ISO-8601 string (or the current UTC timestamp when omitted).",
        example: "ISODate(\"2025-01-01T00:00:00Z\")",
    },
    DocEntry {
        name: "Date",
        category: "BSON Constructor",
        signature: "new Date(isoString | epochMs)",
        description: "Constructs a BSON Date from an ISO-8601 string or epoch milliseconds.",
        example: "new Date(\"2025-01-01T00:00:00Z\")",
    },
    DocEntry {
        name: "NumberInt",
        category: "BSON Constructor",
        signature: "NumberInt(value: number | string)",
        description: "Constructs an explicit 32-bit signed integer (`int32`).",
        example: "NumberInt(42)",
    },
    DocEntry {
        name: "Int32",
        category: "BSON Constructor",
        signature: "Int32(value: number)",
        description: "Constructs an explicit 32-bit signed BSON integer.",
        example: "Int32(42)",
    },
    DocEntry {
        name: "NumberLong",
        category: "BSON Constructor",
        signature: "NumberLong(value: number | string)",
        description: "Constructs a 64-bit signed integer (`int64`). Use a string for integers outside JS safe range.",
        example: "NumberLong(\"9223372036854775807\")",
    },
    DocEntry {
        name: "Long",
        category: "BSON Constructor",
        signature: "Long(value: number | string)",
        description: "Constructs a 64-bit signed BSON integer (`int64`).",
        example: "Long(\"1000000000000\")",
    },
    DocEntry {
        name: "NumberDecimal",
        category: "BSON Constructor",
        signature: "NumberDecimal(value: string)",
        description: "Constructs a high-precision 128-bit IEEE 754 decimal (`Decimal128`).",
        example: "NumberDecimal(\"19.99\")",
    },
    DocEntry {
        name: "Decimal128",
        category: "BSON Constructor",
        signature: "Decimal128(value: string)",
        description: "Constructs a high-precision 128-bit BSON decimal (`Decimal128`).",
        example: "Decimal128(\"19.99\")",
    },
    DocEntry {
        name: "Double",
        category: "BSON Constructor",
        signature: "Double(value: number)",
        description: "Constructs an explicit 64-bit IEEE 754 floating-point BSON double.",
        example: "Double(3.14)",
    },
    DocEntry {
        name: "BinData",
        category: "BSON Constructor",
        signature: "BinData(subtype: number, base64: string)",
        description: "Constructs a BSON Binary value with the given subtype (0 = generic, 4 = UUID) and base64 payload.",
        example: "BinData(0, \"AQIDBA==\")",
    },
    DocEntry {
        name: "Binary",
        category: "BSON Constructor",
        signature: "Binary(base64: string, subtype?: number)",
        description: "Constructs a BSON Binary value.",
        example: "Binary(\"AQIDBA==\", 0)",
    },
    DocEntry {
        name: "UUID",
        category: "BSON Constructor",
        signature: "UUID(hexWithDashes: string)",
        description: "Constructs a BSON Binary subtype 4 UUID from a standard UUID string.",
        example: "UUID(\"550e8400-e29b-41d4-a716-446655440000\")",
    },
    DocEntry {
        name: "Timestamp",
        category: "BSON Constructor",
        signature: "Timestamp({ t: seconds, i: ordinal }) | Timestamp(t, i)",
        description: "Constructs a BSON Timestamp (seconds since epoch plus incrementing ordinal).",
        example: "Timestamp({ t: 1704067200, i: 1 })",
    },
    DocEntry {
        name: "MinKey",
        category: "BSON Constructor",
        signature: "MinKey()",
        description: "Special BSON type that compares lower than all other possible BSON element values.",
        example: "MinKey()",
    },
    DocEntry {
        name: "MaxKey",
        category: "BSON Constructor",
        signature: "MaxKey()",
        description: "Special BSON type that compares higher than all other possible BSON element values.",
        example: "MaxKey()",
    },
    DocEntry {
        name: "RegExp",
        category: "BSON Constructor",
        signature: "RegExp(pattern: string, flags?: string)",
        description: "Constructs a BSON regular expression value.",
        example: "RegExp(\"^alice\", \"i\")",
    },
    DocEntry {
        name: "Code",
        category: "BSON Constructor",
        signature: "Code(jsSource: string)",
        description: "Constructs a BSON JavaScript code value.",
        example: "Code(\"function() { return true; }\")",
    },
];

/// Database methods (`db.<method>(...)`).
pub(crate) const DB_METHODS: &[MethodDoc] = &[
    MethodDoc {
        name: "runCommand",
        signature: "db.runCommand(command: Document)",
        mode: "Read-only / Read-write / Full (depends on command)",
        description: "Runs an arbitrary database command against the current database.",
        example: "db.runCommand({ ping: 1 })",
    },
    MethodDoc {
        name: "adminCommand",
        signature: "db.adminCommand(command: Document)",
        mode: "Read-only / Read-write / Full (depends on command)",
        description: "Runs a database command against the `admin` database.",
        example: "db.adminCommand({ serverStatus: 1 })",
    },
    MethodDoc {
        name: "getCollectionNames",
        signature: "db.getCollectionNames()",
        mode: "Read-only",
        description: "Returns an array containing the names of all collections and views in the current database.",
        example: "db.getCollectionNames()",
    },
    MethodDoc {
        name: "stats",
        signature: "db.stats(scale?: number)",
        mode: "Read-only",
        description: "Returns storage statistics for the current database.",
        example: "db.stats()",
    },
    MethodDoc {
        name: "createCollection",
        signature: "db.createCollection(name: string, options?: Document)",
        mode: "Read-write",
        description: "Explicitly creates a new collection or view with optional storage/validation settings.",
        example: "db.createCollection(\"events\", { capped: true, size: 1048576 })",
    },
    MethodDoc {
        name: "createView",
        signature: "db.createView(view: string, source: string, pipeline: Document[], options?: Document)",
        mode: "Read-write",
        description: "Creates a read-only view by applying an aggregation pipeline to a source collection.",
        example: "db.createView(\"active_users\", \"users\", [{ $match: { active: true } }])",
    },
    MethodDoc {
        name: "dropDatabase",
        signature: "db.dropDatabase()",
        mode: "Full (Destructive)",
        description: "Removes the current database and deletes all associated data files.",
        example: "db.dropDatabase()",
    },
];

/// Collection methods (`db.<collection>.<method>(...)`).
pub(crate) const COLLECTION_METHODS: &[MethodDoc] = &[
    MethodDoc {
        name: "find",
        signature: "db.<col>.find(filter?: Document, projection?: Document, options?: Document)",
        mode: "Read-only",
        description: "Selects documents in a collection or view and returns a cursor that can chain `.sort()`, `.limit()`, `.skip()`, `.projection()`, `.hint()`, and `.collation()`.",
        example: "db.users.find({ status: \"active\" }, { email: 1 }).sort({ createdAt: -1 }).limit(20)",
    },
    MethodDoc {
        name: "findOne",
        signature: "db.<col>.findOne(filter?: Document, projection?: Document, options?: Document)",
        mode: "Read-only",
        description: "Returns a single document matching the specified query criteria.",
        example: "db.users.findOne({ email: \"alice@example.com\" })",
    },
    MethodDoc {
        name: "aggregate",
        signature: "db.<col>.aggregate(pipeline: Document[], options?: Document)",
        mode: "Read-only (Read-write/Full with `$merge` or `$out`)",
        description: "Runs an aggregation pipeline of stages (`$match`, `$group`, `$project`, `$lookup`, ...) over the collection.",
        example: "db.orders.aggregate([{ $match: { status: \"paid\" } }, { $group: { _id: \"$userId\", total: { $sum: \"$amount\" } } }])",
    },
    MethodDoc {
        name: "countDocuments",
        signature: "db.<col>.countDocuments(filter?: Document, options?: Document)",
        mode: "Read-only",
        description: "Returns the accurate count of documents matching the query filter.",
        example: "db.users.countDocuments({ active: true })",
    },
    MethodDoc {
        name: "estimatedDocumentCount",
        signature: "db.<col>.estimatedDocumentCount(options?: Document)",
        mode: "Read-only",
        description: "Returns a fast approximate document count using collection metadata.",
        example: "db.users.estimatedDocumentCount()",
    },
    MethodDoc {
        name: "distinct",
        signature: "db.<col>.distinct(field: string, filter?: Document, options?: Document)",
        mode: "Read-only",
        description: "Finds the distinct values for a specified field across the collection.",
        example: "db.users.distinct(\"country\", { active: true })",
    },
    MethodDoc {
        name: "getIndexes",
        signature: "db.<col>.getIndexes()",
        mode: "Read-only",
        description: "Returns an array of documents describing all indexes on the collection.",
        example: "db.users.getIndexes()",
    },
    MethodDoc {
        name: "insertOne",
        signature: "db.<col>.insertOne(document: Document, options?: Document)",
        mode: "Read-write",
        description: "Inserts a single document into the collection.",
        example: "db.users.insertOne({ email: \"alice@example.com\", active: true })",
    },
    MethodDoc {
        name: "insertMany",
        signature: "db.<col>.insertMany(documents: Document[], options?: Document)",
        mode: "Read-write",
        description: "Inserts multiple documents into the collection.",
        example: "db.users.insertMany([{ name: \"a\" }, { name: \"b\" }])",
    },
    MethodDoc {
        name: "updateOne",
        signature: "db.<col>.updateOne(filter: Document, update: Document, options?: Document)",
        mode: "Read-write",
        description: "Updates the first document matching `filter` using update operators (`$set`, `$inc`, ...).",
        example: "db.users.updateOne({ _id: ObjectId(\"...\") }, { $set: { active: false } })",
    },
    MethodDoc {
        name: "updateMany",
        signature: "db.<col>.updateMany(filter: Document, update: Document, options?: Document)",
        mode: "Read-write (Confirmation on empty filter)",
        description: "Updates all documents matching `filter` using update operators.",
        example: "db.users.updateMany({ status: \"trial\" }, { $set: { reminded: true } })",
    },
    MethodDoc {
        name: "replaceOne",
        signature: "db.<col>.replaceOne(filter: Document, replacement: Document, options?: Document)",
        mode: "Read-write",
        description: "Replaces a single document matching `filter` with a new document (without update operators).",
        example: "db.users.replaceOne({ _id: 1 }, { name: \"Alice\", active: true })",
    },
    MethodDoc {
        name: "deleteOne",
        signature: "db.<col>.deleteOne(filter: Document, options?: Document)",
        mode: "Read-write",
        description: "Removes at most one document matching `filter` from the collection.",
        example: "db.users.deleteOne({ _id: ObjectId(\"...\") })",
    },
    MethodDoc {
        name: "deleteMany",
        signature: "db.<col>.deleteMany(filter: Document, options?: Document)",
        mode: "Read-write (Confirmation on empty filter)",
        description: "Removes all documents matching `filter`. Passing `{}` deletes every document in the collection.",
        example: "db.sessions.deleteMany({ expiredAt: { $lt: ISODate(\"2025-01-01T00:00:00Z\") } })",
    },
    MethodDoc {
        name: "findOneAndUpdate",
        signature: "db.<col>.findOneAndUpdate(filter: Document, update: Document, options?: Document)",
        mode: "Read-write",
        description: "Atomically finds a single document, updates it, and returns the original or updated document.",
        example: "db.counters.findOneAndUpdate({ _id: \"order\" }, { $inc: { seq: 1 } })",
    },
    MethodDoc {
        name: "findOneAndReplace",
        signature: "db.<col>.findOneAndReplace(filter: Document, replacement: Document, options?: Document)",
        mode: "Read-write",
        description: "Atomically finds a single document, replaces it, and returns the document.",
        example: "db.users.findOneAndReplace({ _id: 1 }, { name: \"Alice\" })",
    },
    MethodDoc {
        name: "findOneAndDelete",
        signature: "db.<col>.findOneAndDelete(filter: Document, options?: Document)",
        mode: "Read-write",
        description: "Atomically finds a single document, deletes it, and returns the deleted document.",
        example: "db.jobs.findOneAndDelete({ status: \"queued\" })",
    },
    MethodDoc {
        name: "createIndex",
        signature: "db.<col>.createIndex(keys: Document, options?: Document)",
        mode: "Read-write",
        description: "Creates an index on the specified field(s).",
        example: "db.users.createIndex({ email: 1 }, { unique: true })",
    },
    MethodDoc {
        name: "createIndexes",
        signature: "db.<col>.createIndexes(keyPatterns: Document[], options?: Document)",
        mode: "Read-write",
        description: "Creates one or more indexes on the collection.",
        example: "db.users.createIndexes([{ email: 1 }, { createdAt: -1 }])",
    },
    MethodDoc {
        name: "dropIndex",
        signature: "db.<col>.dropIndex(index: string | Document)",
        mode: "Full (Destructive)",
        description: "Drops the specified index from the collection by name or key specification.",
        example: "db.users.dropIndex(\"email_1\")",
    },
    MethodDoc {
        name: "dropIndexes",
        signature: "db.<col>.dropIndexes(index?: string | string[] | Document)",
        mode: "Full (Destructive)",
        description: "Drops the specified index(es), or all non-`_id` indexes when called with no arguments.",
        example: "db.users.dropIndexes()",
    },
    MethodDoc {
        name: "drop",
        signature: "db.<col>.drop()",
        mode: "Full (Destructive)",
        description: "Removes the collection or view and its indexes from the database.",
        example: "db.temp_import.drop()",
    },
    MethodDoc {
        name: "renameCollection",
        signature: "db.<col>.renameCollection(target: string, dropTarget?: boolean)",
        mode: "Full",
        description: "Renames the collection within the same database.",
        example: "db.users_old.renameCollection(\"users_archive\")",
    },
];

/// Cursor methods chained after `find()` or `aggregate()`.
pub(crate) const CURSOR_METHODS: &[MethodDoc] = &[
    MethodDoc {
        name: "sort",
        signature: ".sort(spec: Document)",
        mode: "Read-only",
        description: "Specifies the order in which matching documents are returned (`1` ascending, `-1` descending).",
        example: ".sort({ createdAt: -1, _id: 1 })",
    },
    MethodDoc {
        name: "limit",
        signature: ".limit(n: number)",
        mode: "Read-only",
        description: "Restricts the maximum number of documents returned by the cursor.",
        example: ".limit(50)",
    },
    MethodDoc {
        name: "skip",
        signature: ".skip(n: number)",
        mode: "Read-only",
        description: "Skips the first `n` documents in the cursor before returning results.",
        example: ".skip(100)",
    },
    MethodDoc {
        name: "projection",
        signature: ".projection(spec: Document)",
        mode: "Read-only",
        description: "Specifies the fields to include (`1`) or exclude (`0`) in returned documents.",
        example: ".projection({ _id: 0, email: 1, status: 1 })",
    },
    MethodDoc {
        name: "hint",
        signature: ".hint(index: string | Document)",
        mode: "Read-only",
        description: "Forces the query optimizer to use a specific index by index name or key pattern.",
        example: ".hint(\"email_1\")",
    },
    MethodDoc {
        name: "collation",
        signature: ".collation(options: Document)",
        mode: "Read-only",
        description: "Specifies language-specific rules for string comparison (locale, strength, case, numeric ordering).",
        example: ".collation({ locale: \"en\", strength: 2 })",
    },
    MethodDoc {
        name: "comment",
        signature: ".comment(text: string)",
        mode: "Read-only",
        description: "Attaches a comment to the query for MongoDB profiler and slow-query logs.",
        example: ".comment(\"admin-audit\")",
    },
    MethodDoc {
        name: "maxTimeMS",
        signature: ".maxTimeMS(milliseconds: number)",
        mode: "Read-only",
        description: "Sets a cumulative server-side execution time limit in milliseconds for the operation.",
        example: ".maxTimeMS(5000)",
    },
    MethodDoc {
        name: "explain",
        signature: ".explain(verbosity?: \"queryPlanner\" | \"executionStats\" | \"allPlansExecution\")",
        mode: "Read-only",
        description: "Returns the query execution plan (and optionally execution statistics) instead of documents.",
        example: ".explain(\"executionStats\")",
    },
    MethodDoc {
        name: "toArray",
        signature: ".toArray()",
        mode: "Read-only",
        description: "Materializes the cursor into an array (accepted for mongosh compatibility).",
        example: "db.users.find({}).toArray()",
    },
    MethodDoc {
        name: "pretty",
        signature: ".pretty()",
        mode: "Read-only",
        description: "Formats cursor output in mongosh (accepted for compatibility; DBDelve renders results in the grid).",
        example: "db.users.find({}).pretty()",
    },
];

/// Valid `.collation({...})` option keys.
pub(crate) const COLLATION_OPTIONS: &[DocEntry] = &[
    DocEntry {
        name: "locale",
        category: "Collation Option",
        signature: "locale: \"<ICU locale>\" | \"simple\"",
        description: "Required ICU locale string (e.g. `\"en\"`, `\"fr\"`, `\"es\"`) or `\"simple\"` for binary comparison.",
        example: "{ locale: \"en\", strength: 2 }",
    },
    DocEntry {
        name: "strength",
        category: "Collation Option",
        signature: "strength: 1 | 2 | 3 | 4 | 5",
        description: "ICU comparison level: `1` base chars, `2` +diacritics, `3` +case/variants (default), `4` punctuation, `5` identical.",
        example: "{ locale: \"en\", strength: 2 }",
    },
    DocEntry {
        name: "caseLevel",
        category: "Collation Option",
        signature: "caseLevel: <boolean>",
        description: "When `true` with `strength: 1` or `2`, includes case comparison.",
        example: "{ locale: \"en\", strength: 1, caseLevel: true }",
    },
    DocEntry {
        name: "caseFirst",
        category: "Collation Option",
        signature: "caseFirst: \"upper\" | \"lower\" | \"off\"",
        description: "Determines sort order of case differences during tertiary level comparisons.",
        example: "{ locale: \"en\", caseFirst: \"upper\" }",
    },
    DocEntry {
        name: "numericOrdering",
        category: "Collation Option",
        signature: "numericOrdering: <boolean>",
        description: "When `true`, compares numeric strings as numbers (`\"10\" > \"2\"`) rather than lexicographically.",
        example: "{ locale: \"en\", numericOrdering: true }",
    },
    DocEntry {
        name: "alternate",
        category: "Collation Option",
        signature: "alternate: \"non-ignorable\" | \"shifted\"",
        description: "Determines whether whitespace and punctuation are considered base characters for comparison.",
        example: "{ locale: \"en\", alternate: \"shifted\" }",
    },
    DocEntry {
        name: "maxVariable",
        category: "Collation Option",
        signature: "maxVariable: \"punct\" | \"space\"",
        description: "Determines which characters are ignorable when `alternate` is `\"shifted\"`.",
        example: "{ locale: \"en\", alternate: \"shifted\", maxVariable: \"space\" }",
    },
    DocEntry {
        name: "backwards",
        category: "Collation Option",
        signature: "backwards: <boolean>",
        description: "When `true`, strings with diacritics sort from the back of the string (French secondary order).",
        example: "{ locale: \"fr\", backwards: true }",
    },
    DocEntry {
        name: "normalization",
        category: "Collation Option",
        signature: "normalization: <boolean>",
        description: "When `true`, checks if text requires Unicode normalization before comparing.",
        example: "{ locale: \"en\", normalization: true }",
    },
];

/// BSON type string names accepted by `$type`.
pub(crate) const BSON_TYPES: &[DocEntry] = &[
    DocEntry {
        name: "double",
        category: "BSON Type (1)",
        signature: "{ <field>: { $type: \"double\" } }",
        description: "64-bit IEEE 754 floating-point number (BSON type code 1).",
        example: "{ price: { $type: \"double\" } }",
    },
    DocEntry {
        name: "string",
        category: "BSON Type (2)",
        signature: "{ <field>: { $type: \"string\" } }",
        description: "UTF-8 string (BSON type code 2).",
        example: "{ email: { $type: \"string\" } }",
    },
    DocEntry {
        name: "object",
        category: "BSON Type (3)",
        signature: "{ <field>: { $type: \"object\" } }",
        description: "Embedded BSON document (BSON type code 3).",
        example: "{ address: { $type: \"object\" } }",
    },
    DocEntry {
        name: "array",
        category: "BSON Type (4)",
        signature: "{ <field>: { $type: \"array\" } }",
        description: "BSON array (BSON type code 4).",
        example: "{ tags: { $type: \"array\" } }",
    },
    DocEntry {
        name: "binData",
        category: "BSON Type (5)",
        signature: "{ <field>: { $type: \"binData\" } }",
        description: "Binary data including UUIDs (BSON type code 5).",
        example: "{ payload: { $type: \"binData\" } }",
    },
    DocEntry {
        name: "objectId",
        category: "BSON Type (7)",
        signature: "{ <field>: { $type: \"objectId\" } }",
        description: "12-byte BSON ObjectId (BSON type code 7).",
        example: "{ _id: { $type: \"objectId\" } }",
    },
    DocEntry {
        name: "bool",
        category: "BSON Type (8)",
        signature: "{ <field>: { $type: \"bool\" } }",
        description: "Boolean true/false (BSON type code 8).",
        example: "{ active: { $type: \"bool\" } }",
    },
    DocEntry {
        name: "date",
        category: "BSON Type (9)",
        signature: "{ <field>: { $type: \"date\" } }",
        description: "UTC datetime in milliseconds since Unix epoch (BSON type code 9).",
        example: "{ createdAt: { $type: \"date\" } }",
    },
    DocEntry {
        name: "null",
        category: "BSON Type (10)",
        signature: "{ <field>: { $type: \"null\" } }",
        description: "BSON Null value (BSON type code 10).",
        example: "{ deletedAt: { $type: \"null\" } }",
    },
    DocEntry {
        name: "regex",
        category: "BSON Type (11)",
        signature: "{ <field>: { $type: \"regex\" } }",
        description: "BSON Regular Expression (BSON type code 11).",
        example: "{ pattern: { $type: \"regex\" } }",
    },
    DocEntry {
        name: "javascript",
        category: "BSON Type (13)",
        signature: "{ <field>: { $type: \"javascript\" } }",
        description: "JavaScript code value (BSON type code 13).",
        example: "{ fn: { $type: \"javascript\" } }",
    },
    DocEntry {
        name: "int",
        category: "BSON Type (16)",
        signature: "{ <field>: { $type: \"int\" } }",
        description: "32-bit signed integer (BSON type code 16).",
        example: "{ age: { $type: \"int\" } }",
    },
    DocEntry {
        name: "timestamp",
        category: "BSON Type (17)",
        signature: "{ <field>: { $type: \"timestamp\" } }",
        description: "Internal MongoDB timestamp (BSON type code 17).",
        example: "{ ts: { $type: \"timestamp\" } }",
    },
    DocEntry {
        name: "long",
        category: "BSON Type (18)",
        signature: "{ <field>: { $type: \"long\" } }",
        description: "64-bit signed integer (BSON type code 18).",
        example: "{ seq: { $type: \"long\" } }",
    },
    DocEntry {
        name: "decimal",
        category: "BSON Type (19)",
        signature: "{ <field>: { $type: \"decimal\" } }",
        description: "128-bit high-precision decimal (BSON type code 19).",
        example: "{ balance: { $type: \"decimal\" } }",
    },
    DocEntry {
        name: "minKey",
        category: "BSON Type (-1)",
        signature: "{ <field>: { $type: \"minKey\" } }",
        description: "BSON MinKey sentinel (BSON type code -1).",
        example: "{ bound: { $type: \"minKey\" } }",
    },
    DocEntry {
        name: "maxKey",
        category: "BSON Type (127)",
        signature: "{ <field>: { $type: \"maxKey\" } }",
        description: "BSON MaxKey sentinel (BSON type code 127).",
        example: "{ bound: { $type: \"maxKey\" } }",
    },
    DocEntry {
        name: "number",
        category: "BSON Type Alias",
        signature: "{ <field>: { $type: \"number\" } }",
        description: "Matches any numeric BSON type: `double`, `int`, `long`, or `decimal`.",
        example: "{ amount: { $type: \"number\" } }",
    },
];

/// Look up documentation for a `$`-prefixed operator across all tables.
pub(crate) fn lookup_operator(name: &str) -> Option<&'static DocEntry> {
    QUERY_OPERATORS
        .iter()
        .chain(PIPELINE_STAGES)
        .chain(UPDATE_OPERATORS)
        .chain(AGG_EXPRESSIONS)
        .find(|entry| entry.name == name)
}

pub(crate) fn lookup_constructor(name: &str) -> Option<&'static DocEntry> {
    BSON_CONSTRUCTORS.iter().find(|entry| entry.name == name)
}

pub(crate) fn lookup_collation_option(name: &str) -> Option<&'static DocEntry> {
    COLLATION_OPTIONS.iter().find(|entry| entry.name == name)
}

pub(crate) fn lookup_bson_type(name: &str) -> Option<&'static DocEntry> {
    BSON_TYPES.iter().find(|entry| entry.name == name)
}

pub(crate) fn lookup_db_method(name: &str) -> Option<&'static MethodDoc> {
    DB_METHODS.iter().find(|entry| entry.name == name)
}

pub(crate) fn lookup_collection_method(name: &str) -> Option<&'static MethodDoc> {
    COLLECTION_METHODS.iter().find(|entry| entry.name == name)
}

pub(crate) fn lookup_cursor_method(name: &str) -> Option<&'static MethodDoc> {
    CURSOR_METHODS.iter().find(|entry| entry.name == name)
}

/// Whether `name` is any known MongoDB `$` operator, stage, expression, or
/// extended-JSON key.
pub(crate) fn is_known_operator(name: &str) -> bool {
    lookup_operator(name).is_some()
        || EXTJSON_OPERATORS.contains(&name)
        || EXTRA_KNOWN_OPERATORS.contains(&name)
}

/// All known operator names for fuzzy suggestion matching.
fn all_known_operators() -> impl Iterator<Item = &'static str> {
    QUERY_OPERATORS
        .iter()
        .chain(PIPELINE_STAGES)
        .chain(UPDATE_OPERATORS)
        .chain(AGG_EXPRESSIONS)
        .map(|entry| entry.name)
        .chain(EXTJSON_OPERATORS.iter().copied())
        .chain(EXTRA_KNOWN_OPERATORS.iter().copied())
}

/// Levenshtein edit distance (case-insensitive for typo suggestions).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().map(|c| c.to_ascii_lowercase()).collect();
    let b: Vec<char> = b.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn closest_match<'a>(
    needle: &str,
    candidates: impl IntoIterator<Item = &'a str>,
    max_distance: usize,
) -> Option<&'a str> {
    let mut best: Option<(&'a str, usize)> = None;
    for candidate in candidates {
        let dist = edit_distance(needle, candidate);
        if dist > 0 && dist <= max_distance && best.is_none_or(|(_, d)| dist < d) {
            best = Some((candidate, dist));
        }
    }
    best.map(|(name, _)| name)
}

// ---------------------------------------------------------------------------
// Context-aware completion detection
// ---------------------------------------------------------------------------

/// The semantic position of the caret inside an MQL buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MongoContext {
    /// After `db.`: collections and database methods.
    Database,
    /// After `db.<collection>.`: collection methods.
    Collection { collection: String },
    /// After `db.<collection>.find(...).` or `aggregate(...).`: cursor methods.
    Cursor { collection: String },
    /// Key position in a query filter or field-mapping document (`find`, `$match`, `$set`, ...).
    FilterKey {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Key position inside a field predicate (`{ age: { $g... } }`).
    OperatorKey {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Key position at top level of a pipeline stage (`aggregate([ { $... } ])`).
    PipelineStage {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Key position inside an aggregation stage body (`$group`, `$addFields`, ...).
    AggregationExpr {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Key position in an update document (`updateOne(filter, { $set: ... })`).
    UpdateOperator {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Key position in a sort document (`.sort({ ... })`, `$sort: { ... }`).
    SortKey {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Value position in a sort document (`1` ascending / `-1` descending).
    SortValue,
    /// Key position in a projection document (`find(f, { ... })`, `.projection({ ... })`, `$project`).
    ProjectionKey {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Value position in a projection document (`1` include / `0` exclude).
    ProjectionValue,
    /// Argument of `.hint(...)`: index names or key patterns.
    Hint {
        collection: Option<String>,
        quoted: Option<char>,
    },
    /// Key position in `.collation({ ... })`.
    CollationKey { quoted: Option<char> },
    /// Value position of `{ field: { $type: ... } }`.
    BsonTypeValue { quoted: Option<char> },
    /// Value position after `:` in a document: BSON constructors and literals.
    Value { collection: Option<String> },
}

#[derive(Clone, Debug)]
enum Frame {
    Paren {
        method: String,
        collection: Option<String>,
        arg_index: usize,
    },
    Bracket,
    Brace {
        expecting_value: bool,
        last_key: Option<String>,
    },
}

/// Detect the MQL completion context at byte offset `at` (typically `word.start`).
///
/// Handles half-typed buffers, quoted keys (`{"$g`, `{"sta`), nested documents,
/// pipeline stages, update documents, `.sort()`, `.projection()`, `.hint()`,
/// `.collation()`, `$type` values, and value positions after `:`.
pub(crate) fn completion_context(text: &str, at: usize) -> Option<MongoContext> {
    let at = at.min(text.len());
    let start = super::statements(text)
        .into_iter()
        .map(|span| span.start)
        .rfind(|&start| start <= at)
        .unwrap_or(0);
    let bytes = text.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut calls: Vec<(usize, usize)> = Vec::new();
    let mut open_parens: Vec<usize> = Vec::new();
    let mut last_non_ws = b'(';
    let mut last_token_before_colon: Option<String> = None;
    let mut open_quote: Option<char> = None;
    let mut i = start;

    while i < at {
        let byte = bytes[i];
        let next = bytes.get(i + 1).copied();
        match byte {
            b'"' | b'\'' | b'`' => {
                let quote = byte;
                let content_start = i + 1;
                i += 1;
                while i < at && bytes[i] != quote {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                if i >= at {
                    // Cursor is inside an unclosed string literal!
                    // Template strings are not valid MQL keys/hints/types.
                    if quote == b'`' {
                        return None;
                    }
                    open_quote = Some(quote as char);
                    break;
                }
                last_token_before_colon = Some(text[content_start..i].to_string());
            }
            b'/' if next == Some(b'/') => {
                i = text[i..].find('\n').map_or(text.len(), |end| i + end);
                if i >= at {
                    return None;
                }
                continue;
            }
            b'/' if next == Some(b'*') => {
                i = text[i + 2..]
                    .find("*/")
                    .map_or(text.len(), |end| i + 2 + end + 2);
                if i > at {
                    return None;
                }
                continue;
            }
            b'/' if b"(,:[{!&|?;=".contains(&last_non_ws) => {
                let mut class = false;
                i += 1;
                while i < at && (class || bytes[i] != b'/') && bytes[i] != b'\n' {
                    match bytes[i] {
                        b'\\' => i += 1,
                        b'[' => class = true,
                        b']' => class = false,
                        _ => {}
                    }
                    i += 1;
                }
                if i >= at {
                    return None;
                }
            }
            b'(' => {
                let (method, collection) = call_owner(text, i, &calls, start);
                open_parens.push(i);
                stack.push(Frame::Paren {
                    method,
                    collection,
                    arg_index: 0,
                });
                last_token_before_colon = None;
            }
            b'[' => {
                stack.push(Frame::Bracket);
                last_token_before_colon = None;
            }
            b'{' => {
                stack.push(Frame::Brace {
                    expecting_value: false,
                    last_key: None,
                });
                last_token_before_colon = None;
            }
            b')' => {
                if let Some(opened) = open_parens.pop() {
                    calls.push((opened, i));
                }
                if matches!(stack.last(), Some(Frame::Paren { .. })) {
                    stack.pop();
                }
                last_token_before_colon = None;
            }
            b']' => {
                if matches!(stack.last(), Some(Frame::Bracket)) {
                    stack.pop();
                }
                last_token_before_colon = None;
            }
            b'}' => {
                if matches!(stack.last(), Some(Frame::Brace { .. })) {
                    stack.pop();
                }
                last_token_before_colon = None;
            }
            b':' => {
                if let Some(Frame::Brace {
                    expecting_value,
                    last_key,
                }) = stack.last_mut()
                {
                    *expecting_value = true;
                    *last_key = last_token_before_colon.take();
                }
            }
            b',' => {
                match stack.last_mut() {
                    Some(Frame::Paren { arg_index, .. }) => *arg_index += 1,
                    Some(Frame::Brace {
                        expecting_value,
                        last_key,
                    }) => {
                        *expecting_value = false;
                        *last_key = None;
                    }
                    _ => {}
                }
                last_token_before_colon = None;
            }
            b if is_mql_ident_byte(b) => {
                let tok_start = i;
                while i + 1 < at && is_mql_ident_byte(bytes[i + 1]) {
                    i += 1;
                }
                last_token_before_colon = Some(text[tok_start..=i].to_string());
            }
            _ => {}
        }
        if !byte.is_ascii_whitespace() {
            last_non_ws = byte;
        }
        i += 1;
    }

    // Member access right after `.` (outside strings).
    if open_quote.is_none() && at > start && bytes[at - 1] == b'.' {
        return match classify_receiver(text, at - 1, &calls, start)? {
            ReceiverKind::Database => Some(MongoContext::Database),
            ReceiverKind::Collection(collection) => Some(MongoContext::Collection { collection }),
            ReceiverKind::Cursor(collection) => Some(MongoContext::Cursor { collection }),
        };
    }

    classify_container_context(&stack, open_quote)
}

fn classify_container_context(stack: &[Frame], quoted: Option<char>) -> Option<MongoContext> {
    let paren_idx = stack
        .iter()
        .rposition(|frame| matches!(frame, Frame::Paren { .. }));

    let (method, collection, arg_index) = match paren_idx {
        Some(idx) => match &stack[idx] {
            Frame::Paren {
                method,
                collection,
                arg_index,
            } => (method.as_str(), collection.clone(), *arg_index),
            _ => unreachable!(),
        },
        None => ("", None, 0),
    };

    let inner_frames = match paren_idx {
        Some(idx) => &stack[idx + 1..],
        None => stack,
    };

    // Directly inside `.hint(...)` (no brace opened yet): complete index names!
    if inner_frames.is_empty() {
        if method == "hint" && arg_index == 0 {
            return Some(MongoContext::Hint { collection, quoted });
        }
        return None;
    }

    // Inside a brace?
    let Some(Frame::Brace {
        expecting_value,
        last_key,
    }) = inner_frames.last()
    else {
        return None;
    };

    let brace_keys: Vec<Option<&str>> = inner_frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Brace { last_key, .. } => Some(last_key.as_deref()),
            _ => None,
        })
        .collect();
    let brace_depth = brace_keys.len();
    let parent_key = brace_depth.checked_sub(2).and_then(|idx| brace_keys[idx]);

    // Check if we are inside a `$type: ...` value regardless of method.
    if *expecting_value && last_key.as_deref() == Some("$type") {
        return Some(MongoContext::BsonTypeValue { quoted });
    }

    // If inside a string literal in value position (other than `$type`), suppress!
    if *expecting_value && quoted.is_some() {
        return None;
    }

    // Value position after `:`
    if *expecting_value {
        if (method == "sort" && brace_depth == 1)
            || (method == "aggregate" && parent_key == Some("$sort"))
        {
            return Some(MongoContext::SortValue);
        }
        if (method == "projection" && brace_depth == 1)
            || (matches!(method, "find" | "findOne") && arg_index == 1 && brace_depth == 1)
            || (method == "aggregate" && parent_key == Some("$project"))
        {
            return Some(MongoContext::ProjectionValue);
        }
        return Some(MongoContext::Value { collection });
    }

    // Key position inside `{ ... }`
    match method {
        "collation" if brace_depth == 1 => Some(MongoContext::CollationKey { quoted }),
        "sort" if brace_depth == 1 => Some(MongoContext::SortKey { collection, quoted }),
        "hint" if brace_depth == 1 => Some(MongoContext::SortKey { collection, quoted }),
        "projection" if brace_depth == 1 => {
            Some(MongoContext::ProjectionKey { collection, quoted })
        }
        "find" | "findOne" if arg_index == 1 && brace_depth == 1 => {
            Some(MongoContext::ProjectionKey { collection, quoted })
        }
        "aggregate" if arg_index == 0 => {
            // Expect `inner_frames` to start with `Bracket` (pipeline array).
            let starts_with_array = matches!(inner_frames.first(), Some(Frame::Bracket));
            if starts_with_array && brace_depth == 1 {
                return Some(MongoContext::PipelineStage { collection, quoted });
            }
            let stage_key = brace_keys.first().copied().flatten();
            match stage_key {
                Some("$match") => {
                    if brace_depth == 2 || parent_key.is_some_and(|k| k.starts_with('$')) {
                        Some(MongoContext::FilterKey { collection, quoted })
                    } else {
                        Some(MongoContext::OperatorKey { collection, quoted })
                    }
                }
                Some("$sort") if brace_depth == 2 => {
                    Some(MongoContext::SortKey { collection, quoted })
                }
                Some("$project") if brace_depth == 2 => {
                    Some(MongoContext::ProjectionKey { collection, quoted })
                }
                _ => Some(MongoContext::AggregationExpr { collection, quoted }),
            }
        }
        "updateOne" | "updateMany" | "findOneAndUpdate" if arg_index == 1 => {
            if matches!(inner_frames.first(), Some(Frame::Bracket)) {
                if brace_depth == 1 {
                    return Some(MongoContext::PipelineStage { collection, quoted });
                }
                return Some(MongoContext::AggregationExpr { collection, quoted });
            }
            if brace_depth == 1 {
                return Some(MongoContext::UpdateOperator { collection, quoted });
            }
            if brace_depth == 2 {
                // Inside `{ $set: { <field>: ... } }` -> offer collection fields!
                return Some(MongoContext::FilterKey { collection, quoted });
            }
            // Depth >= 3 inside e.g. `{ $push: { tags: { $each: ... } } }`
            Some(MongoContext::UpdateOperator { collection, quoted })
        }
        _ => {
            // Query filter document (e.g. `find`, `findOne`, `countDocuments`,
            // `deleteOne`, `deleteMany`, `updateOne` arg 0, raw filter bar).
            if let Some(pk) = parent_key
                && !pk.starts_with('$')
            {
                return Some(MongoContext::OperatorKey { collection, quoted });
            }
            Some(MongoContext::FilterKey { collection, quoted })
        }
    }
}

fn is_mql_ident_byte(b: u8) -> bool {
    b == b'$' || b == b'_' || b.is_ascii_alphanumeric()
}

enum ChainLink<'t> {
    Name(&'t str),
    Call(&'t str, &'t str),
}

enum ReceiverKind {
    Database,
    Collection(String),
    Cursor(String),
}

/// Extract the `(method_name, collection_name)` owning the `(` at `paren_at`.
fn call_owner(
    text: &str,
    paren_at: usize,
    calls: &[(usize, usize)],
    floor: usize,
) -> (String, Option<String>) {
    let mut links = parse_chain(text, paren_at, calls, floor);
    let method = match links.pop() {
        Some(ChainLink::Name(name)) => name.to_string(),
        _ => return (String::new(), None),
    };
    let collection = match resolve_receiver(&links) {
        Some(ReceiverKind::Collection(col) | ReceiverKind::Cursor(col)) => Some(col),
        _ => None,
    };
    (method, collection)
}

fn classify_receiver(
    text: &str,
    dot_at: usize,
    calls: &[(usize, usize)],
    floor: usize,
) -> Option<ReceiverKind> {
    let links = parse_chain(text, dot_at, calls, floor);
    resolve_receiver(&links)
}

fn parse_chain<'t>(
    text: &'t str,
    mut end: usize,
    calls: &[(usize, usize)],
    floor: usize,
) -> Vec<ChainLink<'t>> {
    let name_start = |end: usize| {
        let len = text[floor..end]
            .bytes()
            .rev()
            .take_while(|&b| is_mql_ident_byte(b))
            .count();
        end - len
    };
    let mut pieces = Vec::new();
    loop {
        end = floor + text[floor..end].trim_end().len();
        let call = (end > floor && text.as_bytes()[end - 1] == b')')
            .then(|| calls.iter().find(|(_, closed)| *closed == end - 1))
            .flatten()
            .copied();
        let next_end = match call {
            Some((open, close)) => {
                let start = name_start(open);
                if start == open {
                    return Vec::new();
                }
                pieces.push(ChainLink::Call(&text[start..open], &text[open + 1..close]));
                start
            }
            None => {
                let start = name_start(end);
                if start == end {
                    return Vec::new();
                }
                pieces.push(ChainLink::Name(&text[start..end]));
                start
            }
        };
        let before = floor + text[floor..next_end].trim_end().len();
        if before > floor && text.as_bytes()[before - 1] == b'.' {
            end = before - 1;
        } else {
            break;
        }
    }
    pieces.reverse();
    pieces
}

fn resolve_receiver(links: &[ChainLink<'_>]) -> Option<ReceiverKind> {
    let (first, mut rest) = links.split_first()?;
    if !matches!(first, ChainLink::Name("db")) {
        return None;
    }
    if let Some((ChainLink::Call("getSiblingDB", _), after)) = rest.split_first() {
        rest = after;
    }
    if rest.is_empty() {
        return Some(ReceiverKind::Database);
    }
    let (collection, after) = match rest.split_first()? {
        (ChainLink::Call("getCollection", arg), after) => (unquote_js(arg.trim())?, after),
        (ChainLink::Name(first_part), after) => {
            let mut name = (*first_part).to_string();
            let mut tail = after;
            while let Some((ChainLink::Name(part), next)) = tail.split_first() {
                name.push('.');
                name.push_str(part);
                tail = next;
            }
            (name, tail)
        }
        _ => return None,
    };
    if after.is_empty() {
        return Some(ReceiverKind::Collection(collection));
    }
    match after.first()? {
        ChainLink::Call("find" | "aggregate", _) => Some(ReceiverKind::Cursor(collection)),
        _ => None,
    }
}

fn unquote_js(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let quote = bytes[0];
    if (quote != b'"' && quote != b'\'') || bytes[bytes.len() - 1] != quote {
        return None;
    }
    Some(raw[1..raw.len() - 1].to_string())
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// The kind of MQL fragment edited outside a full query buffer (e.g. a raw
/// filter bar or query options panel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum FragmentKind {
    Filter,
    Projection,
    Sort,
    Collation,
    Hint,
}

impl FragmentKind {
    /// Synthetic prefix placing a standalone fragment into its MQL call site
    /// so completion and hover resolve the exact MongoDB context.
    pub(crate) fn completion_prefix(self) -> &'static str {
        match self {
            Self::Filter => "db.c.find(\n",
            Self::Projection => "db.c.find({}, ",
            Self::Sort => "db.c.find({}).sort(",
            Self::Collation => "db.c.find({}).collation(",
            Self::Hint => "db.c.find({}).hint(",
        }
    }
}

/// Produce live diagnostics for a full MQL buffer.
pub(crate) fn diagnostics(
    text: &str,
    catalog: Option<&Catalog>,
    columns: Option<&ColumnCache>,
) -> Vec<Diagnostic> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let rope = Rope::from_str(text);
    let mut out = Vec::new();
    let readings = read(text);

    // Parse once with tree-sitter for accurate AST spans on valid statements.
    let mut parser = Parser::new();
    let tree = parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .ok()
        .and_then(|()| parser.parse(text, None));

    let catalog_collections: Vec<String> = catalog
        .map(|cat| {
            cat.schemas
                .iter()
                .flat_map(|schema| schema.relations.iter().map(|rel| rel.name.clone()))
                .collect()
        })
        .unwrap_or_default();

    for (span, reading) in readings {
        match reading {
            Err(err) => {
                let err_range = error_byte_range(text, err.at, &span);
                out.push(make_diagnostic(
                    &rope,
                    err_range,
                    DiagnosticSeverity::Error,
                    "parse-error",
                    err.message,
                    None,
                ));
            }
            Ok(target) => {
                check_statement(
                    text,
                    &rope,
                    tree.as_ref().map(|t| t.root_node()),
                    &span,
                    &target,
                    &catalog_collections,
                    columns,
                    &mut out,
                );
            }
        }
    }

    out
}

/// Validate a standalone MQL fragment (e.g. raw filter bar `{ status: "open" }`).
pub(crate) fn fragment_diagnostics(
    text: &str,
    kind: FragmentKind,
    collection: Option<&str>,
    catalog: Option<&Catalog>,
    columns: Option<&ColumnCache>,
) -> Vec<Diagnostic> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let col = collection.unwrap_or("c");
    let col_expr = format!("db.getCollection({})", super::quoted(col));
    let (prefix, suffix) = match kind {
        FragmentKind::Filter => (format!("{col_expr}.find("), ")".to_string()),
        FragmentKind::Projection => (format!("{col_expr}.find({{}}, "), ")".to_string()),
        FragmentKind::Sort => (format!("{col_expr}.find({{}}).sort("), ")".to_string()),
        FragmentKind::Collation => (format!("{col_expr}.find({{}}).collation("), ")".to_string()),
        FragmentKind::Hint => (format!("{col_expr}.find({{}}).hint("), ")".to_string()),
    };
    let wrapped = format!("{prefix}{text}{suffix}");
    let shift = prefix.len();
    let end_limit = shift + text.len();
    let wrapped_rope = Rope::from_str(&wrapped);
    let frag_rope = Rope::from_str(text);

    // Do not warn about unknown collection for synthetic `db.getCollection("c")`.
    let effective_catalog = collection.and(catalog);
    let raw_diags = diagnostics(&wrapped, effective_catalog, columns);
    let mut out = Vec::new();
    for diag in raw_diags {
        if diag.code.as_deref() == Some("unknown-collection") {
            continue;
        }
        let raw_start = wrapped_rope.position_to_offset(&diag.range.start);
        let raw_end = wrapped_rope.position_to_offset(&diag.range.end);
        // Clamp parse errors reported at the synthetic closing `)` back to fragment EOF.
        let (start, end) = if raw_start >= end_limit {
            let s = text.len().saturating_sub(1);
            (s, text.len())
        } else if raw_end <= shift {
            continue;
        } else {
            (
                raw_start.saturating_sub(shift),
                raw_end.saturating_sub(shift).min(text.len()),
            )
        };
        let mut rebased = diag;
        rebased.range = frag_rope.offset_to_position(start)..frag_rope.offset_to_position(end);
        out.push(rebased);
    }

    // Extra fragment-specific semantic checks:
    if let Some(root) = parse_js(&wrapped) {
        if kind == FragmentKind::Collation {
            check_collation_keys(&wrapped, &frag_rope, root, shift, end_limit, &mut out);
        } else if kind == FragmentKind::Hint
            && let (Some(col), Some(cols)) = (collection, columns)
        {
            check_hint_index(text, &frag_rope, col, cols, &mut out);
        }
    }

    out
}

/// Push diagnostics onto a GPUI `EditorState` and reset stale entries.
pub(crate) fn apply_diagnostics(editor: &mut EditorState, diags: Vec<Diagnostic>) {
    let rope = editor.text().clone();
    if let Some(set) = editor.diagnostics_mut() {
        set.reset(&rope);
        set.extend(diags);
    }
}

fn parse_js(text: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .ok()?;
    parser.parse(text, None)
}

#[allow(clippy::too_many_arguments)]
fn check_statement(
    text: &str,
    rope: &Rope,
    root: Option<Node<'_>>,
    span: &Range<usize>,
    target: &Target,
    catalog_collections: &[String],
    columns: Option<&ColumnCache>,
    out: &mut Vec<Diagnostic>,
) {
    let Target::Collection {
        database,
        collection,
        call,
        cursor,
    } = target
    else {
        // Still check operators & safety in `db.runCommand(...)` / `db.adminCommand(...)`.
        if let Target::Database { call, .. } = target
            && let Some(root) = root
        {
            for arg in &call.args {
                check_operators_in_span(text, rope, root, &arg.span, false, out);
            }
        }
        return;
    };

    // 1. Unknown collection hint (only for current database, when catalog is loaded).
    if database.is_none()
        && !catalog_collections.is_empty()
        && !catalog_collections.iter().any(|c| c == collection)
        && let Some(col_span) = find_collection_span(text, span, collection)
    {
        let suggestion = closest_match(
            collection,
            catalog_collections.iter().map(String::as_str),
            2,
        );
        let message = match suggestion {
            Some(best) => format!(
                "Collection `{collection}` is not in the loaded catalog. Did you mean `{best}`?"
            ),
            None => format!("Collection `{collection}` is not in the loaded catalog."),
        };
        let data = suggestion.map(|best| serde_json::json!({ "replacement": best }));
        out.push(make_diagnostic(
            rope,
            col_span,
            DiagnosticSeverity::Hint,
            "unknown-collection",
            message,
            data,
        ));
    }

    // 2. Unfiltered deleteMany({}) safety warning.
    if call.method == Method::DeleteMany
        && let Some(arg0) = call.args.first()
        && matches!(&arg0.value, Value::Document(fields) if fields.is_empty())
    {
        out.push(make_diagnostic(
            rope,
            arg0.span.clone(),
            DiagnosticSeverity::Warning,
            "unfiltered-delete-many",
            "Unfiltered `deleteMany({})` deletes every document in the collection.".to_string(),
            None,
        ));
    }

    // 3. Operator validation, `$out` safety warning, and server-side JS warnings.
    if let Some(root) = root {
        if call.method == Method::Aggregate {
            if let Some(pipeline) = call.args.first() {
                for stage_span in &pipeline.items {
                    check_pipeline_stage(text, rope, root, stage_span, out);
                }
            }
            for arg in call.args.iter().skip(1) {
                check_operators_in_span(text, rope, root, &arg.span, false, out);
            }
        } else {
            for arg in &call.args {
                check_operators_in_span(text, rope, root, &arg.span, false, out);
            }
        }
        for link in cursor {
            for arg in &link.args {
                check_operators_in_span(text, rope, root, &arg.span, false, out);
            }
            if link.method == CursorMethod::Collation
                && let Some(arg0) = link.args.first()
            {
                check_collation_in_span(text, rope, root, &arg0.span, out);
            }
        }

        // 4. Soft hint for unknown top-level field names when sampled structure is cached.
        if let Some(described) = columns.and_then(|cache| find_described(cache, collection))
            && !described.columns.is_empty()
        {
            let known_fields: Vec<&str> = described.columns.iter().map(String::as_str).collect();
            let field_spans = top_level_field_doc_spans(call, cursor);
            for doc_span in field_spans {
                check_top_level_fields(text, rope, root, &doc_span, collection, &known_fields, out);
            }
        }
    }
}

fn check_pipeline_stage(
    text: &str,
    rope: &Rope,
    root: Node<'_>,
    stage_span: &Range<usize>,
    out: &mut Vec<Diagnostic>,
) {
    // Check top-level stage key(s) specifically against PIPELINE_STAGES.
    let Some(obj) = find_node_in_span(root, stage_span, "object") else {
        check_operators_in_span(text, rope, root, stage_span, false, out);
        return;
    };
    let mut cursor = obj.walk();
    for child in obj.named_children(&mut cursor) {
        if child.kind() != "pair" {
            continue;
        }
        let Some(key_node) = child.child_by_field_name("key") else {
            continue;
        };
        let (key_name, quoted) = extract_key(text, key_node);
        if key_name == "$out" {
            out.push(make_diagnostic(
                rope,
                key_node.byte_range(),
                DiagnosticSeverity::Warning,
                "out-replaces-collection",
                "`$out` replaces the entire target collection if it already exists. Consider `$merge` to update incrementally.".to_string(),
                None,
            ));
        } else if key_name.starts_with('$')
            && !PIPELINE_STAGES.iter().any(|s| s.name == key_name)
            && !EXTRA_KNOWN_OPERATORS.contains(&key_name.as_str())
        {
            let suggestion = closest_match(&key_name, PIPELINE_STAGES.iter().map(|s| s.name), 2);
            let message = match suggestion {
                Some(best) => format!(
                    "Unknown aggregation pipeline stage `{key_name}`. Did you mean `{best}`?"
                ),
                None => format!("Unknown aggregation pipeline stage `{key_name}`."),
            };
            let data = suggestion.map(|best| {
                serde_json::json!({
                    "replacement": format_replacement(best, quoted),
                })
            });
            out.push(make_diagnostic(
                rope,
                key_node.byte_range(),
                DiagnosticSeverity::Warning,
                "unknown-operator",
                message,
                data,
            ));
        }
        if let Some(val_node) = child.child_by_field_name("value") {
            check_operators_in_node(text, rope, val_node, false, out);
        }
    }
}

fn check_operators_in_span(
    text: &str,
    rope: &Rope,
    root: Node<'_>,
    span: &Range<usize>,
    in_literal: bool,
    out: &mut Vec<Diagnostic>,
) {
    let Some(node) = root.descendant_for_byte_range(span.start, span.end) else {
        return;
    };
    check_operators_in_node(text, rope, node, in_literal, out);
}

fn check_operators_in_node(
    text: &str,
    rope: &Rope,
    node: Node<'_>,
    in_literal: bool,
    out: &mut Vec<Diagnostic>,
) {
    if in_literal {
        return;
    }
    if node.kind() == "pair" {
        if let Some(key_node) = node.child_by_field_name("key") {
            let (key_name, quoted) = extract_key(text, key_node);
            if key_name == "$literal" {
                return;
            }
            if matches!(key_name.as_str(), "$where" | "$function" | "$accumulator") {
                out.push(make_diagnostic(
                    rope,
                    key_node.byte_range(),
                    DiagnosticSeverity::Warning,
                    "server-side-js",
                    format!(
                        "`{key_name}` executes server-side JavaScript, requires Full mode, and may impact performance."
                    ),
                    None,
                ));
            } else if key_name.starts_with('$') && !is_known_operator(&key_name) {
                let suggestion = closest_match(&key_name, all_known_operators(), 2);
                let message = match suggestion {
                    Some(best) => {
                        format!("Unknown MongoDB operator `{key_name}`. Did you mean `{best}`?")
                    }
                    None => format!("Unknown MongoDB operator `{key_name}`."),
                };
                let data = suggestion.map(|best| {
                    serde_json::json!({
                        "replacement": format_replacement(best, quoted),
                    })
                });
                out.push(make_diagnostic(
                    rope,
                    key_node.byte_range(),
                    DiagnosticSeverity::Warning,
                    "unknown-operator",
                    message,
                    data,
                ));
            }
        }
        if let Some(value_node) = node.child_by_field_name("value") {
            check_operators_in_node(text, rope, value_node, false, out);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        check_operators_in_node(text, rope, child, false, out);
    }
}

fn check_collation_in_span(
    text: &str,
    rope: &Rope,
    root: Node<'_>,
    span: &Range<usize>,
    out: &mut Vec<Diagnostic>,
) {
    let Some(obj) = find_node_in_span(root, span, "object") else {
        return;
    };
    let mut cursor = obj.walk();
    for child in obj.named_children(&mut cursor) {
        if child.kind() != "pair" {
            continue;
        }
        let Some(key_node) = child.child_by_field_name("key") else {
            continue;
        };
        let (key_name, quoted) = extract_key(text, key_node);
        if lookup_collation_option(&key_name).is_none() {
            let suggestion = closest_match(&key_name, COLLATION_OPTIONS.iter().map(|o| o.name), 2);
            let message = match suggestion {
                Some(best) => {
                    format!("Unknown collation option `{key_name}`. Did you mean `{best}`?")
                }
                None => format!("Unknown collation option `{key_name}`."),
            };
            let data = suggestion
                .map(|best| serde_json::json!({ "replacement": format_replacement(best, quoted) }));
            out.push(make_diagnostic(
                rope,
                key_node.byte_range(),
                DiagnosticSeverity::Warning,
                "unknown-collation-option",
                message,
                data,
            ));
        }
    }
}

fn check_collation_keys(
    wrapped: &str,
    frag_rope: &Rope,
    tree: tree_sitter::Tree,
    shift: usize,
    end_limit: usize,
    out: &mut Vec<Diagnostic>,
) {
    let span = shift..end_limit;
    let Some(obj) = find_node_in_span(tree.root_node(), &span, "object") else {
        return;
    };
    let mut cursor = obj.walk();
    for child in obj.named_children(&mut cursor) {
        if child.kind() != "pair" {
            continue;
        }
        let Some(key_node) = child.child_by_field_name("key") else {
            continue;
        };
        let range = key_node.byte_range();
        if range.start < shift || range.end > end_limit {
            continue;
        }
        let (key_name, _) = extract_key(wrapped, key_node);
        if lookup_collation_option(&key_name).is_none() {
            let suggestion = closest_match(&key_name, COLLATION_OPTIONS.iter().map(|o| o.name), 2);
            let message = match suggestion {
                Some(best) => {
                    format!("Unknown collation option `{key_name}`. Did you mean `{best}`?")
                }
                None => format!("Unknown collation option `{key_name}`."),
            };
            let rebased = (range.start - shift)..(range.end - shift);
            out.push(make_diagnostic(
                frag_rope,
                rebased,
                DiagnosticSeverity::Warning,
                "unknown-collation-option",
                message,
                None,
            ));
        }
    }
}

fn check_hint_index(
    text: &str,
    rope: &Rope,
    collection: &str,
    columns: &ColumnCache,
    out: &mut Vec<Diagnostic>,
) {
    let trimmed = text.trim();
    let Some(index_name) = unquote_js(trimmed) else {
        return;
    };
    let Some(described) = find_described(columns, collection) else {
        return;
    };
    if described.indexes.is_empty()
        || described
            .indexes
            .iter()
            .any(|(name, _)| name == &index_name)
    {
        return;
    }
    let start = text.find(trimmed).unwrap_or(0);
    let end = start + trimmed.len();
    let suggestion = closest_match(
        &index_name,
        described.indexes.iter().map(|(n, _)| n.as_str()),
        3,
    );
    let message = match suggestion {
        Some(best) => {
            format!("Index `{index_name}` was not found on `{collection}`. Did you mean `{best}`?")
        }
        None => format!("Index `{index_name}` was not found on `{collection}`."),
    };
    out.push(make_diagnostic(
        rope,
        start..end,
        DiagnosticSeverity::Hint,
        "unknown-index",
        message,
        None,
    ));
}

fn top_level_field_doc_spans(
    call: &super::Call<Method>,
    cursor: &[super::Call<CursorMethod>],
) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    match call.method {
        Method::Find | Method::FindOne => {
            if let Some(arg0) = call.args.first() {
                spans.push(arg0.span.clone());
            }
            if let Some(arg1) = call.args.get(1) {
                spans.push(arg1.span.clone());
            }
        }
        Method::CountDocuments
        | Method::DeleteOne
        | Method::DeleteMany
        | Method::FindOneAndDelete
        | Method::UpdateOne
        | Method::UpdateMany
        | Method::ReplaceOne
        | Method::FindOneAndUpdate
        | Method::FindOneAndReplace => {
            if let Some(arg0) = call.args.first() {
                spans.push(arg0.span.clone());
            }
        }
        _ => {}
    }
    for link in cursor {
        if matches!(link.method, CursorMethod::Sort | CursorMethod::Projection)
            && let Some(arg0) = link.args.first()
        {
            spans.push(arg0.span.clone());
        }
    }
    spans
}

fn check_top_level_fields(
    text: &str,
    rope: &Rope,
    root: Node<'_>,
    doc_span: &Range<usize>,
    collection: &str,
    known_fields: &[&str],
    out: &mut Vec<Diagnostic>,
) {
    let Some(obj) = find_node_in_span(root, doc_span, "object") else {
        return;
    };
    let mut cursor = obj.walk();
    for child in obj.named_children(&mut cursor) {
        if child.kind() != "pair" {
            continue;
        }
        let Some(key_node) = child.child_by_field_name("key") else {
            continue;
        };
        let (key_name, _) = extract_key(text, key_node);
        if key_name.is_empty() || key_name.starts_with('$') || key_name == "_id" {
            continue;
        }
        // Accept full dotted paths if either the full path or its root segment was sampled.
        let root_segment = key_name.split('.').next().unwrap_or(&key_name);
        if known_fields
            .iter()
            .any(|&f| f == key_name || f == root_segment)
        {
            continue;
        }
        let suggestion = closest_match(&key_name, known_fields.iter().copied(), 2);
        let message = match suggestion {
            Some(best) => format!(
                "Field `{key_name}` was not seen in sampled documents of `{collection}`. Did you mean `{best}`?"
            ),
            None => {
                format!("Field `{key_name}` was not seen in sampled documents of `{collection}`.")
            }
        };
        out.push(make_diagnostic(
            rope,
            key_node.byte_range(),
            DiagnosticSeverity::Hint,
            "unknown-field",
            message,
            None,
        ));
    }
}

fn find_collection_span(
    text: &str,
    stmt_span: &Range<usize>,
    collection: &str,
) -> Option<Range<usize>> {
    let slice = &text[stmt_span.clone()];
    // `db.getCollection("users")`
    if let Some(pos) = slice.find("getCollection") {
        let after = &slice[pos..];
        if let Some(found) = after.find(collection) {
            let start = stmt_span.start + pos + found;
            return Some(start..start + collection.len());
        }
    }
    // `db.users.find(...)`
    let needle = format!(".{collection}");
    if let Some(pos) = slice.find(&needle) {
        let start = stmt_span.start + pos + 1;
        return Some(start..start + collection.len());
    }
    None
}

fn find_node_in_span<'t>(root: Node<'t>, span: &Range<usize>, kind: &str) -> Option<Node<'t>> {
    let mut node = root.descendant_for_byte_range(span.start, span.end)?;
    if node.kind() == kind {
        return Some(node);
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == kind && child.start_byte() >= span.start && child.end_byte() <= span.end
        {
            return Some(child);
        }
    }
    while let Some(parent) = node.parent() {
        if parent.kind() == kind
            && parent.start_byte() >= span.start
            && parent.end_byte() <= span.end
        {
            return Some(parent);
        }
        node = parent;
    }
    None
}

fn extract_key(text: &str, node: Node<'_>) -> (String, Option<char>) {
    let raw = &text[node.byte_range()];
    if let Some(unquoted) = unquote_js(raw) {
        let q = raw.chars().next();
        (unquoted, q)
    } else {
        (raw.to_string(), None)
    }
}

fn format_replacement(name: &str, quoted: Option<char>) -> String {
    match quoted {
        Some(q) => format!("{q}{name}{q}"),
        None => name.to_string(),
    }
}

fn error_byte_range(text: &str, at: usize, stmt_span: &Range<usize>) -> Range<usize> {
    let at = at.min(text.len());
    if at < text.len() && at < stmt_span.end {
        // Highlight up to the end of the token or 1 char so the squiggle is visible.
        let bytes = text.as_bytes();
        let mut end = at;
        if is_mql_ident_byte(bytes[at]) {
            while end < text.len() && is_mql_ident_byte(bytes[end]) {
                end += 1;
            }
        } else {
            end = text[at..].chars().next().map_or(at, |c| at + c.len_utf8());
        }
        return at..end.max(at);
    }
    // Error at EOF of statement: underline the last character of the statement.
    let end = stmt_span.end.min(text.len());
    let start = text[..end]
        .char_indices()
        .next_back()
        .map_or(0, |(idx, _)| idx);
    start..end
}

fn make_diagnostic(
    rope: &Rope,
    byte_range: Range<usize>,
    severity: DiagnosticSeverity,
    code: &'static str,
    message: String,
    data: Option<serde_json::Value>,
) -> Diagnostic {
    let start: Position = rope.offset_to_position(byte_range.start);
    let end: Position = rope.offset_to_position(byte_range.end);
    let mut diag = Diagnostic::new(start..end, message)
        .with_severity(severity)
        .with_code(code)
        .with_source("mql");
    diag.data = data;
    diag
}

fn find_described(columns: &ColumnCache, collection: &str) -> Option<Described> {
    columns
        .borrow()
        .iter()
        .find_map(|((_, rel), state)| match state {
            ColumnState::Loaded(desc) if rel == collection => Some(desc.clone()),
            _ => None,
        })
}

// ---------------------------------------------------------------------------
// Hover Provider
// ---------------------------------------------------------------------------

/// In-process hover provider for MongoDB editors and raw filter bars.
pub(crate) struct MongoHoverProvider {
    catalog: Option<Arc<Catalog>>,
    columns: ColumnCache,
    /// Optional fixed `(schema, collection)` scope for raw filter bars and
    /// query option fragments.
    scope: Option<(String, String)>,
    /// Standalone fragment wrapper when hovering outside a full query buffer.
    fragment: Option<FragmentKind>,
}

impl MongoHoverProvider {
    pub(crate) fn new(
        catalog: Option<Arc<Catalog>>,
        columns: ColumnCache,
        scope: Option<(String, String)>,
    ) -> Self {
        let fragment = scope.as_ref().map(|_| FragmentKind::Filter);
        Self {
            catalog,
            columns,
            scope,
            fragment,
        }
    }

    pub(crate) fn for_fragment(
        catalog: Option<Arc<Catalog>>,
        columns: ColumnCache,
        scope: Option<(String, String)>,
        kind: FragmentKind,
    ) -> Self {
        Self {
            catalog,
            columns,
            scope,
            fragment: Some(kind),
        }
    }

    /// Compute hover documentation for `text` at byte `offset`.
    /// Separated from `HoverProvider::hover` for direct unit testing.
    pub(crate) fn hover_at(&self, text: &str, offset: usize) -> Option<(Range<usize>, String)> {
        if text.is_empty() || offset > text.len() {
            return None;
        }
        // Check token at offset (handling quoted strings like `"$gt"` or `"string"` too).
        let (token, span, was_quoted) = symbol_at(text, offset)?;

        // 1. `$`-prefixed operator
        if token.starts_with('$') {
            if let Some(doc) = lookup_operator(&token) {
                return Some((span, doc.markdown()));
            }
            return None;
        }

        // 2. BSON constructor
        if !was_quoted && let Some(doc) = lookup_constructor(&token) {
            return Some((span, doc.markdown()));
        }

        // 3. Methods after `.` (`db.method`, `db.col.method`, `.cursorMethod`)
        if !was_quoted && span.start > 0 && text.as_bytes()[span.start - 1] == b'.' {
            let ctx = completion_context(text, span.start);
            match ctx {
                Some(MongoContext::Database) => {
                    if let Some(doc) = lookup_db_method(&token) {
                        return Some((span, doc.markdown()));
                    }
                    if let Some(md) = self.collection_hover(&token) {
                        return Some((span, md));
                    }
                }
                Some(MongoContext::Collection { .. }) => {
                    if let Some(doc) = lookup_collection_method(&token) {
                        return Some((span, doc.markdown()));
                    }
                    // Dotted collection name like `db.system.views`
                    if let Some(md) = self.collection_hover(&token) {
                        return Some((span, md));
                    }
                }
                Some(MongoContext::Cursor { .. }) => {
                    if let Some(doc) = lookup_cursor_method(&token) {
                        return Some((span, doc.markdown()));
                    }
                }
                _ => {}
            }
        }

        // 4. Context-sensitive lookup inside documents: collation, BSON `$type`, or collection field.
        let ctx = self.effective_context(text, span.start);
        match ctx {
            Some(MongoContext::CollationKey { .. }) => {
                if let Some(doc) = lookup_collation_option(&token) {
                    return Some((span, doc.markdown()));
                }
            }
            Some(MongoContext::BsonTypeValue { .. }) => {
                if let Some(doc) = lookup_bson_type(&token) {
                    return Some((span, doc.markdown()));
                }
            }
            Some(
                MongoContext::FilterKey { collection, .. }
                | MongoContext::SortKey { collection, .. }
                | MongoContext::ProjectionKey { collection, .. }
                | MongoContext::AggregationExpr { collection, .. },
            ) => {
                let col = self
                    .scope
                    .as_ref()
                    .map(|(_, c)| c.as_str())
                    .or(collection.as_deref());
                if let Some(col) = col
                    && let Some(md) = self.field_hover(col, &token)
                {
                    return Some((span, md));
                }
            }
            _ => {}
        }

        // 5. Fallback: method or collection lookup when pointer is directly on a known method/collection.
        if !was_quoted {
            if let Some(doc) = lookup_collection_method(&token)
                .or_else(|| lookup_cursor_method(&token))
                .or_else(|| lookup_db_method(&token))
            {
                return Some((span, doc.markdown()));
            }
            if let Some(md) = self.collection_hover(&token) {
                return Some((span, md));
            }
        }

        None
    }

    fn effective_context(&self, text: &str, at: usize) -> Option<MongoContext> {
        if let Some(kind) = self.fragment {
            let prefix = kind.completion_prefix();
            let wrapped = format!("{prefix}{text}");
            return completion_context(&wrapped, prefix.len() + at);
        }
        completion_context(text, at)
    }

    fn collection_hover(&self, name: &str) -> Option<String> {
        let catalog = self.catalog.as_ref()?;
        let (schema_name, rel_kind) = catalog.schemas.iter().find_map(|schema| {
            schema
                .relations
                .iter()
                .find(|rel| rel.name == name)
                .map(|rel| (schema.name.as_str(), rel.kind))
        })?;
        let kind_label = match rel_kind {
            RelationKind::View | RelationKind::MaterializedView => "View",
            _ => "Collection",
        };
        let mut md = format!("**`{name}`** — *{kind_label}* (`{schema_name}`)");
        if let Some(desc) = find_described(&self.columns, name) {
            if !desc.column_types.is_empty() {
                md.push_str("\n\n**Sampled fields:**\n");
                for (field, ty) in desc.column_types.iter().take(12) {
                    md.push_str(&format!("- `{field}`: `{ty}`\n"));
                }
                if desc.column_types.len() > 12 {
                    md.push_str(&format!("- *…and {} more*\n", desc.column_types.len() - 12));
                }
            }
            if !desc.indexes.is_empty() {
                md.push_str("\n**Indexes:**\n");
                for (idx_name, def) in desc.indexes.iter().take(6) {
                    md.push_str(&format!("- `{idx_name}`: `{def}`\n"));
                }
            }
        }
        Some(md)
    }

    fn field_hover(&self, collection: &str, field: &str) -> Option<String> {
        let desc = find_described(&self.columns, collection)?;
        let ty = desc
            .column_types
            .iter()
            .find(|(name, _)| name == field)
            .map(|(_, ty)| ty.as_str());
        let has_col = ty.is_some() || desc.columns.iter().any(|c| c == field);
        if !has_col {
            return None;
        }
        let mut md = format!("**`{collection}.{field}`**");
        if let Some(ty) = ty
            && !ty.is_empty()
        {
            md.push_str(&format!(" — `{ty}`"));
        }
        let matching_indexes: Vec<&(String, String)> = desc
            .indexes
            .iter()
            .filter(|(_, def)| def.contains(&format!("\"{field}\"")) || def.contains(field))
            .collect();
        if !matching_indexes.is_empty() {
            md.push_str("\n\n**Indexed by:**\n");
            for (idx_name, def) in matching_indexes {
                md.push_str(&format!("- `{idx_name}`: `{def}`\n"));
            }
        }
        Some(md)
    }
}

impl HoverProvider for MongoHoverProvider {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<Result<Option<Hover>>> {
        let source = text.to_string();
        let hover = self
            .hover_at(&source, offset)
            .map(|(range, markdown)| Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: markdown,
                }),
                range: Some(lsp_types::Range {
                    start: text.offset_to_position(range.start),
                    end: text.offset_to_position(range.end),
                }),
            });
        Task::ready(Ok(hover))
    }
}

/// Extract the identifier or quoted string token covering `offset`.
fn symbol_at(text: &str, offset: usize) -> Option<(String, Range<usize>, bool)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let idx = if offset < bytes.len() && is_mql_ident_byte(bytes[offset]) {
        offset
    } else if offset > 0 && is_mql_ident_byte(bytes[offset - 1]) {
        offset - 1
    } else if offset < bytes.len() && matches!(bytes[offset], b'"' | b'\'') {
        offset
    } else {
        return None;
    };

    // Check if inside a quoted string on the same line (e.g. `"$eq"` or `"address.city"`).
    let line_start = text[..idx].rfind('\n').map_or(0, |n| n + 1);
    let line_end = text[idx..].find('\n').map_or(text.len(), |n| idx + n);
    let line = &text[line_start..line_end];
    let rel = idx - line_start;
    if let Some((q_start, q_end)) = enclosing_quote_on_line(line, rel) {
        let abs_start = line_start + q_start;
        let abs_end = line_start + q_end;
        let inner = &text[abs_start + 1..abs_end - 1];
        if !inner.is_empty() {
            return Some((inner.to_string(), abs_start..abs_end, true));
        }
    }

    if !is_mql_ident_byte(bytes[idx]) {
        return None;
    }
    let mut start = idx;
    while start > 0 && is_mql_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < bytes.len() && is_mql_ident_byte(bytes[end]) {
        end += 1;
    }
    (start < end).then(|| (text[start..end].to_string(), start..end, false))
}

fn enclosing_quote_on_line(line: &str, pos: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            if i < bytes.len() {
                let end = i + 1;
                if pos >= start && pos < end {
                    return Some((start, end));
                }
            }
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Code Action Provider
// ---------------------------------------------------------------------------

/// In-process code action provider for MongoDB query editors:
/// - Quick fix for misspelled `$` operators
/// - Quick fix for misspelled collection names
/// - Format MongoDB query action (using `mql::format`)
pub(crate) struct MongoCodeActionProvider {
    catalog: Option<Arc<Catalog>>,
    columns: ColumnCache,
}

impl MongoCodeActionProvider {
    pub(crate) fn new(catalog: Option<Arc<Catalog>>, columns: ColumnCache) -> Self {
        Self { catalog, columns }
    }

    /// Compute available code actions for `text` and selected byte `range`.
    /// Separated from `CodeActionProvider::code_actions` for direct unit testing.
    #[allow(clippy::mutable_key_type)]
    pub(crate) fn actions_for(&self, text: &str, range: Range<usize>) -> Vec<CodeAction> {
        let rope = Rope::from_str(text);
        let diags = diagnostics(text, self.catalog.as_deref(), Some(&self.columns));
        let mut actions = Vec::new();
        let mut seen_titles = HashSet::new();
        let uri: Uri = "file:///query.mql".parse().expect("valid static URI");

        for diag in diags {
            let diag_start = rope.position_to_offset(&diag.range.start);
            let diag_end = rope.position_to_offset(&diag.range.end);
            let overlaps = if range.is_empty() {
                range.start >= diag_start && range.start <= diag_end
            } else {
                diag_start < range.end && diag_end > range.start
            };
            if !overlaps {
                continue;
            }
            let Some(code) = diag.code.as_deref() else {
                continue;
            };
            if !matches!(
                code,
                "unknown-operator" | "unknown-collection" | "unknown-collation-option"
            ) {
                continue;
            }
            let Some(replacement) = diag
                .data
                .as_ref()
                .and_then(|d| d.get("replacement"))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let title = format!("Replace with `{replacement}`");
            if !seen_titles.insert(title.clone()) {
                continue;
            }
            let edit = TextEdit {
                range: lsp_types::Range {
                    start: diag.range.start,
                    end: diag.range.end,
                },
                new_text: replacement.to_string(),
            };
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), vec![edit]);
            actions.push(CodeAction {
                title,
                kind: Some(CodeActionKind::QUICKFIX),
                is_preferred: Some(true),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        if let Ok(formatted) = super::format(text)
            && formatted != text
        {
            let full_edit = TextEdit {
                range: lsp_types::Range {
                    start: Position::new(0, 0),
                    end: rope.offset_to_position(text.len()),
                },
                new_text: formatted,
            };
            let mut changes = HashMap::new();
            changes.insert(uri, vec![full_edit]);
            actions.push(CodeAction {
                title: "Format MongoDB query".to_string(),
                kind: Some(CodeActionKind::new("source.format")),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        actions
    }
}

impl CodeActionProvider for MongoCodeActionProvider {
    fn id(&self) -> SharedString {
        "mql-lsp".into()
    }

    fn code_actions(
        &self,
        state: Entity<EditorState>,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        let text = state.read(cx).text().to_string();
        let actions = self.actions_for(&text, range);
        Task::ready(Ok(actions))
    }

    fn perform_code_action(
        &self,
        state: Entity<EditorState>,
        action: CodeAction,
        _push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        if let Some(changes) = action.edit.and_then(|w| w.changes) {
            let edits: Vec<TextEdit> = changes.into_values().flatten().collect();
            if !edits.is_empty() {
                state.update(cx, |editor, cx| {
                    editor.apply_lsp_edits(&edits, window, cx);
                });
            }
        }
        Task::ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::db::{Relation, Schema};
    use crate::mql::DbMethod;

    fn sample_catalog() -> Catalog {
        Catalog {
            schemas: vec![Schema {
                name: "app".into(),
                relations: vec![
                    Relation {
                        name: "users".into(),
                        kind: RelationKind::Table,
                        partition_of: None,
                        size: None,
                        rows: None,
                    },
                    Relation {
                        name: "orders".into(),
                        kind: RelationKind::Table,
                        partition_of: None,
                        size: None,
                        rows: None,
                    },
                    Relation {
                        name: "active_users".into(),
                        kind: RelationKind::View,
                        partition_of: None,
                        size: None,
                        rows: None,
                    },
                ],
                routines: vec![],
                sequences: vec![],
            }],
            database: None,
            ..Default::default()
        }
    }

    fn sample_columns() -> ColumnCache {
        let mut map = HashMap::new();
        map.insert(
            ("app".into(), "users".into()),
            ColumnState::Loaded(Described {
                columns: vec![
                    "_id".into(),
                    "email".into(),
                    "age".into(),
                    "status".into(),
                    "createdAt".into(),
                ],
                column_types: vec![
                    ("_id".into(), "objectId".into()),
                    ("email".into(), "string".into()),
                    ("age".into(), "int32".into()),
                    ("status".into(), "string".into()),
                    ("createdAt".into(), "date".into()),
                ],
                indexes: vec![
                    ("_id_".into(), "{\"_id\":1}".into()),
                    ("email_1".into(), "{\"email\":1} unique".into()),
                ],
                ..Described::default()
            }),
        );
        Rc::new(RefCell::new(map))
    }

    #[test]
    fn metadata_covers_all_mql_methods() {
        for method in DbMethod::ALL {
            assert!(
                lookup_db_method(method.name()).is_some(),
                "missing DbMethod doc for {}",
                method.name()
            );
        }
        for method in Method::ALL {
            assert!(
                lookup_collection_method(method.name()).is_some(),
                "missing Method doc for {}",
                method.name()
            );
        }
        for method in CursorMethod::ALL {
            assert!(
                lookup_cursor_method(method.name()).is_some(),
                "missing CursorMethod doc for {}",
                method.name()
            );
        }
    }

    #[test]
    fn diagnostics_report_parse_errors_unknown_operators_safety_and_hints() {
        let catalog = sample_catalog();
        let columns = sample_columns();

        // Parse error
        let parse_diags = diagnostics("db.users.find({ status: })", Some(&catalog), Some(&columns));
        assert!(
            parse_diags
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Error
                    && d.code.as_deref() == Some("parse-error")),
            "{parse_diags:#?}"
        );

        // Misspelled operator with suggestion
        let op_diags = diagnostics(
            "db.users.find({ age: { $gtt: 20 } })",
            Some(&catalog),
            Some(&columns),
        );
        let op_warn = op_diags
            .iter()
            .find(|d| d.code.as_deref() == Some("unknown-operator"))
            .expect("must warn on $gtt");
        assert_eq!(op_warn.severity, DiagnosticSeverity::Warning);
        assert!(op_warn.message.contains("$gt"), "{}", op_warn.message);

        // Valid extended JSON should NOT trigger unknown-operator
        let extjson = diagnostics(
            r#"db.users.find({ _id: { "$oid": "507f1f77bcf86cd799439011" } })"#,
            Some(&catalog),
            Some(&columns),
        );
        assert!(
            extjson.is_empty(),
            "extJSON should have no diagnostics: {extjson:#?}"
        );

        // Unknown collection hint with suggestion
        let col_diags = diagnostics("db.usrs.find({})", Some(&catalog), Some(&columns));
        let col_hint = col_diags
            .iter()
            .find(|d| d.code.as_deref() == Some("unknown-collection"))
            .expect("must hint on unknown collection");
        assert_eq!(col_hint.severity, DiagnosticSeverity::Hint);
        assert!(col_hint.message.contains("users"), "{}", col_hint.message);

        // Unknown field hint (soft hint only)
        let field_diags = diagnostics(
            "db.users.find({ emial: \"a@b.c\" })",
            Some(&catalog),
            Some(&columns),
        );
        let field_hint = field_diags
            .iter()
            .find(|d| d.code.as_deref() == Some("unknown-field"))
            .expect("must hint on unknown field");
        assert_eq!(field_hint.severity, DiagnosticSeverity::Hint);
        assert!(
            field_hint.message.contains("email"),
            "{}",
            field_hint.message
        );

        // Safety warnings: $where, deleteMany({}), $out
        let where_diags = diagnostics(
            "db.users.find({ $where: \"this.age > 18\" })",
            Some(&catalog),
            Some(&columns),
        );
        assert!(
            where_diags
                .iter()
                .any(|d| d.code.as_deref() == Some("server-side-js")
                    && d.severity == DiagnosticSeverity::Warning),
            "{where_diags:#?}"
        );

        let delete_diags = diagnostics("db.users.deleteMany({})", Some(&catalog), Some(&columns));
        assert!(
            delete_diags
                .iter()
                .any(|d| d.code.as_deref() == Some("unfiltered-delete-many")
                    && d.severity == DiagnosticSeverity::Warning),
            "{delete_diags:#?}"
        );

        let out_diags = diagnostics(
            "db.users.aggregate([{ $match: { status: \"active\" } }, { $out: \"backup\" }])",
            Some(&catalog),
            Some(&columns),
        );
        assert!(
            out_diags
                .iter()
                .any(|d| d.code.as_deref() == Some("out-replaces-collection")
                    && d.severity == DiagnosticSeverity::Warning),
            "{out_diags:#?}"
        );
    }

    #[test]
    fn fragment_diagnostics_validate_filter_collation_and_hint() {
        let catalog = sample_catalog();
        let columns = sample_columns();

        // Filter fragment with unknown operator
        let filter_diags = fragment_diagnostics(
            "{ age: { $gtt: 10 } }",
            FragmentKind::Filter,
            Some("users"),
            Some(&catalog),
            Some(&columns),
        );
        assert!(
            filter_diags
                .iter()
                .any(|d| d.code.as_deref() == Some("unknown-operator")),
            "{filter_diags:#?}"
        );
        // Range must be rebased to the fragment (line 0, start near "$gtt")
        let d = &filter_diags[0];
        assert_eq!(d.range.start.line, 0);
        assert_eq!(d.range.start.character, 9);

        // Collation fragment with misspelled key
        let coll_diags = fragment_diagnostics(
            "{ local: \"en\" }",
            FragmentKind::Collation,
            Some("users"),
            Some(&catalog),
            Some(&columns),
        );
        assert!(
            coll_diags
                .iter()
                .any(|d| d.code.as_deref() == Some("unknown-collation-option")
                    && d.message.contains("locale")),
            "{coll_diags:#?}"
        );

        // Projection and Sort fragments validate syntax and field hints
        let proj_diags = fragment_diagnostics(
            "{ emial: 1 }",
            FragmentKind::Projection,
            Some("users"),
            Some(&catalog),
            Some(&columns),
        );
        assert!(
            proj_diags
                .iter()
                .any(|d| d.code.as_deref() == Some("unknown-field")),
            "{proj_diags:#?}"
        );
        let sort_diags = fragment_diagnostics(
            "{ age: -1 }",
            FragmentKind::Sort,
            Some("users"),
            Some(&catalog),
            Some(&columns),
        );
        assert!(sort_diags.is_empty(), "{sort_diags:#?}");

        // Hint fragment with unknown index name
        let hint_diags = fragment_diagnostics(
            "\"emial_1\"",
            FragmentKind::Hint,
            Some("users"),
            Some(&catalog),
            Some(&columns),
        );
        assert!(
            hint_diags.iter().any(
                |d| d.code.as_deref() == Some("unknown-index") && d.message.contains("email_1")
            ),
            "{hint_diags:#?}"
        );
    }

    #[test]
    fn hover_returns_markdown_for_operators_constructors_methods_collections_and_fields() {
        let provider =
            MongoHoverProvider::new(Some(Arc::new(sample_catalog())), sample_columns(), None);

        let q = r#"db.users.find({ age: { "$gte": 21 }, _id: ObjectId("507f1f77bcf86cd799439011") }).sort({ email: -1 })"#;

        let (_, op_md) = provider.hover_at(q, q.find("$gte").unwrap()).unwrap();
        assert!(op_md.contains("$gte") && op_md.contains("greater than or equal"));

        let (_, ctor_md) = provider.hover_at(q, q.find("ObjectId").unwrap()).unwrap();
        assert!(ctor_md.contains("ObjectId") && ctor_md.contains("12-byte"));

        let (_, method_md) = provider.hover_at(q, q.find("find").unwrap()).unwrap();
        assert!(method_md.contains("find") && method_md.contains("Read-only"));

        let (_, cursor_md) = provider.hover_at(q, q.find("sort").unwrap()).unwrap();
        assert!(cursor_md.contains("sort") && cursor_md.contains("ascending"));

        let (_, col_md) = provider.hover_at(q, q.find("users").unwrap()).unwrap();
        assert!(col_md.contains("users") && col_md.contains("email") && col_md.contains("email_1"));

        let (_, field_md) = provider.hover_at(q, q.find("email").unwrap()).unwrap();
        assert!(
            field_md.contains("users.email")
                && field_md.contains("string")
                && field_md.contains("email_1")
        );
    }

    #[test]
    fn code_actions_offer_quickfixes_and_format() {
        let provider =
            MongoCodeActionProvider::new(Some(Arc::new(sample_catalog())), sample_columns());

        // Misspelled operator quickfix
        let q = "db.users.find({ age: { $gtt: 20 } })";
        let at = q.find("$gtt").unwrap();
        let actions = provider.actions_for(q, at..at);
        assert!(
            actions.iter().any(
                |a| a.title == "Replace with `$gt`" && a.kind == Some(CodeActionKind::QUICKFIX)
            ),
            "{actions:#?}"
        );

        // Misspelled collection quickfix
        let q2 = "db.usrs.find({})";
        let at2 = q2.find("usrs").unwrap();
        let actions2 = provider.actions_for(q2, at2..at2);
        assert!(
            actions2
                .iter()
                .any(|a| a.title == "Replace with `users`"
                    && a.kind == Some(CodeActionKind::QUICKFIX)),
            "{actions2:#?}"
        );

        // Format query action when formatting changes layout
        let q3 = "db.users.find({a:1,b:2})";
        let actions3 = provider.actions_for(q3, 0..0);
        assert!(
            actions3.iter().any(|a| a.title == "Format MongoDB query"
                && a.kind == Some(CodeActionKind::new("source.format"))),
            "{actions3:#?}"
        );
    }

    #[test]
    fn completion_context_detects_all_mql_positions() {
        let at_end = |s: &str| completion_context(s, s.len());

        assert_eq!(at_end("db."), Some(MongoContext::Database));
        assert_eq!(
            at_end("db.users."),
            Some(MongoContext::Collection {
                collection: "users".into()
            })
        );
        assert_eq!(
            at_end("db.users.find({})."),
            Some(MongoContext::Cursor {
                collection: "users".into()
            })
        );
        assert_eq!(
            at_end("db.users.find({ "),
            Some(MongoContext::FilterKey {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end(r#"db.users.find({ "$"#),
            Some(MongoContext::FilterKey {
                collection: Some("users".into()),
                quoted: Some('"'),
            })
        );
        assert_eq!(
            at_end("db.users.find({ age: { "),
            Some(MongoContext::OperatorKey {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end("db.users.aggregate([ { "),
            Some(MongoContext::PipelineStage {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end("db.users.updateOne({}, { "),
            Some(MongoContext::UpdateOperator {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end("db.users.find({}).sort({ "),
            Some(MongoContext::SortKey {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end("db.users.find({}).sort({ age: "),
            Some(MongoContext::SortValue)
        );
        assert_eq!(
            at_end("db.users.find({}, { "),
            Some(MongoContext::ProjectionKey {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end("db.users.find({}, { email: "),
            Some(MongoContext::ProjectionValue)
        );
        assert_eq!(
            at_end("db.users.find({}).projection({ "),
            Some(MongoContext::ProjectionKey {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end("db.users.find({}).hint("),
            Some(MongoContext::Hint {
                collection: Some("users".into()),
                quoted: None,
            })
        );
        assert_eq!(
            at_end("db.users.find({}).hint(\""),
            Some(MongoContext::Hint {
                collection: Some("users".into()),
                quoted: Some('"'),
            })
        );
        assert_eq!(
            at_end("db.users.find({}).collation({ "),
            Some(MongoContext::CollationKey { quoted: None })
        );
        assert_eq!(
            at_end("db.users.find({ age: { $type: "),
            Some(MongoContext::BsonTypeValue { quoted: None })
        );
        assert_eq!(
            at_end("db.users.find({ age: { $type: \""),
            Some(MongoContext::BsonTypeValue { quoted: Some('"') })
        );
        assert_eq!(
            at_end("db.users.find({ createdAt: "),
            Some(MongoContext::Value {
                collection: Some("users".into()),
            })
        );
        // Normal string value stays suppressed
        assert_eq!(at_end("db.users.find({ status: \"act"), None);
    }

    #[test]
    fn hover_for_fragment_docs_projection_fields_and_collation_options() {
        let catalog = Arc::new(sample_catalog());
        let cols = sample_columns();

        let proj_hover = MongoHoverProvider::for_fragment(
            Some(catalog.clone()),
            cols.clone(),
            Some(("app".into(), "users".into())),
            FragmentKind::Projection,
        );
        let proj_text = r#"{"email": 1, "_id": 0}"#;
        let email_pos = proj_text.find("email").unwrap();
        let (_, proj_doc) = proj_hover
            .hover_at(proj_text, email_pos + 1)
            .expect("projection field hover");
        assert!(proj_doc.contains("email"));
        assert!(proj_doc.contains("string"));

        let coll_hover = MongoHoverProvider::for_fragment(
            Some(catalog),
            cols,
            Some(("app".into(), "users".into())),
            FragmentKind::Collation,
        );
        let coll_text = r#"{"locale": "en", "strength": 2}"#;
        let strength_pos = coll_text.find("strength").unwrap();
        let (_, coll_doc) = coll_hover
            .hover_at(coll_text, strength_pos + 2)
            .expect("collation option hover");
        assert!(coll_doc.contains("strength"));
    }
}
