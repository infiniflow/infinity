// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The scalar-function whitelist.
//!
//! C++ binds a call against the catalog's function registry: `FunctionSet::GetFunctionSet`
//! (`src/function/function_set_impl.cpp:27`) looks the name up through
//! `NewCatalog::GetFunctionSetByName` (`src/storage/catalog/new_catalog_static_impl.cpp:1553`),
//! which lower-cases the name and raises `Status::FunctionNotFound` on a miss
//! (`src/planner/expression_binder_impl.cpp:453`). A typo is therefore a bind-time
//! error, never a NULL value.
//!
//! This module is the Rust counterpart: the names below are the ones registered by
//! `BuiltinFunctions` from `src/function/scalar/**` (`NewCatalog::AddFunctionSet`) plus the
//! special functions of `RegisterSpecialFunction`
//! (`src/function/builtin_functions_impl.cpp:199`). [`check_function`] rejects anything
//! else, and [`func`] is the validating constructor for [`Expr::Func`].

use crate::Expr;

/// Scalar functions that [`crate::Expr::eval`] implements, spelled as the C++
/// `FunctionSet` names. Aliases that C++ registers as separate sets (or that the
/// reference parser accepts) are listed alongside their primary spelling.
///
/// `REGEX` is registered because C++ registers it, but the planner turns it into
/// [`crate::Expr::Regex`] so its pattern is matched against the column's text.
pub const SCALAR_FUNCTIONS: &[&str] = &[
    // arithmetic / numeric
    "ABS",
    "CEIL",
    "CEILING",
    "EXP",
    "FLOOR",
    "LN",
    "LOG10",
    "LOG2",
    "POW",
    "POWER",
    "ROUND",
    "SQRT",
    "TRUNC",
    "TRUNCATE",
    // string
    "CHAR_LENGTH",
    "CHAR_POSITION",
    "ILIKE",
    "INSTR",
    "LEN",
    "LENGTH",
    "LIKE",
    "LOWER",
    "LTRIM",
    "MD5",
    "NOT_ILIKE",
    "NOT_LIKE",
    "REGEX",
    "REVERSE",
    "RTRIM",
    "STRPOS",
    "SUBSTR",
    "SUBSTRING",
    "TRIM",
    "UPPER",
    // predicate helpers
    "ISFINITE",
    "ISINF",
    "ISNAN",
    "IS_NOT_NULL",
    "IS_NULL",
    // date / time
    "CENTURY",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATEPART",
    "DATE_PART",
    "DAY",
    "DAYOFMONTH",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "EPOCH",
    "ERA",
    "EXTRACT",
    "HOUR",
    "INTERVAL",
    "MINUTE",
    "MONTH",
    "QUARTER",
    "SECOND",
    "WEEK",
    "WEEKDAY",
    "WEEKOFYEAR",
    "YEAR",
    // json
    "JSON_CONTAINS",
    "JSON_EXISTS_PATH",
    "JSON_EXTRACT",
    "JSON_EXTRACT_BOOL",
    "JSON_EXTRACT_DOUBLE",
    "JSON_EXTRACT_FLOAT",
    "JSON_EXTRACT_INT",
    "JSON_EXTRACT_ISNULL",
    "JSON_EXTRACT_STRING",
    "PARSE_JSON",
    // cast
    "CAST",
    // machine learning: `RegisterFDEFunction`, implemented by `crate::fde`
    "FDE",
];

/// The fields `EXTRACT(<field> FROM x)` may name. The reference parser rewrites the
/// form to `extract_<field>(x)` and only emits `extract_year`, `extract_month`,
/// `extract_day`, `extract_hour`, `extract_minute` and `extract_second`
/// (`src/parser/expression_parser.cpp:2537`); the remaining entries are the fields
/// [`crate::Expr::eval`] understands as date parts.
pub const EXTRACT_FIELDS: &[&str] = &[
    "CENTURY",
    "DAY",
    "DAYOFMONTH",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "EPOCH",
    "ERA",
    "HOUR",
    "MINUTE",
    "MONTH",
    "QUARTER",
    "SECOND",
    "WEEK",
    "WEEKDAY",
    "WEEKOFYEAR",
    "YEAR",
];

/// Names that are not scalar calls: the executor resolves `SUBQUERY`/`EXISTS`
/// before an expression is compiled, and the planner turns the search
/// pseudo-columns and the full-text filters into hidden columns or dedicated
/// [`crate::Expr`] nodes. C++ knows them through `AddSpecialFunction`, so they
/// must not be reported as unknown. The remaining C++ specials
/// (`CREATE_TIMESTAMP`, `DELETE_TIMESTAMP`, the `*_FACTORS` columns) are listed
/// for the same reason even though this planner does not resolve them yet.
pub const SPECIAL_FUNCTIONS: &[&str] = &[
    "CREATE_TIMESTAMP",
    "DELETE_TIMESTAMP",
    "DISTANCE",
    "DISTANCE_FACTORS",
    "EXISTS",
    "FILTER_FULLTEXT",
    "FILTER_TEXT",
    "ROW_ID",
    "SCORE",
    "SCORE_FACTORS",
    "SIMILARITY",
    "SIMILARITY_FACTORS",
    "SUBQUERY",
    // The executor expands `UNNEST(col)` itself: `rewrite_unnest_expr`
    // (infinity-executor/src/lib.rs:1395) maps it to the synthetic column that
    // the expansion appends before the expression is compiled.
    "UNNEST",
];

/// Prefix the reference parser gives the rewritten `EXTRACT` call.
const EXTRACT_PREFIX: &str = "EXTRACT_";

/// True when `name` is a function this crate can compile: a scalar from
/// [`SCALAR_FUNCTIONS`], an `extract_<field>` call, or a name the planner and
/// executor resolve themselves ([`SPECIAL_FUNCTIONS`]). The lookup is
/// case-insensitive, matching `NewCatalog::GetFunctionSetByName`.
pub fn is_known_function(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    if let Some(field) = up.strip_prefix(EXTRACT_PREFIX) {
        return EXTRACT_FIELDS.contains(&field);
    }
    SCALAR_FUNCTIONS.contains(&up.as_str()) || SPECIAL_FUNCTIONS.contains(&up.as_str())
}

/// Checks that `name` names a function this crate implements, returning the
/// bind-time error the reference reports for an unknown name.
pub fn check_function(name: &str) -> Result<(), String> {
    if is_known_function(name) {
        Ok(())
    } else {
        Err(format!("unknown function '{name}'"))
    }
}

/// Builds a scalar call, rejecting an unknown function name. This is the only
/// constructor callers should use for [`Expr::Func`].
pub fn func(name: &str, args: Vec<Expr>) -> Result<Expr, String> {
    check_function(name)?;
    Ok(Expr::Func {
        name: name.to_string(),
        args,
    })
}

#[cfg(test)]
#[path = "registry_tests_ut.rs"]
mod tests;
