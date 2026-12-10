//! STORED generated columns (`GENERATED ALWAYS AS (expr) STORED`).
//!
//! A generated column's value is a pure function of the other columns of the
//! same row. The catalog keeps the canonical SQL text of the expression on
//! [`Column::generated`]; every row-writing path recomputes it (see
//! [`Exec::apply_generated`]) after defaults and BEFORE ROW triggers and before
//! NOT NULL / CHECK / UNIQUE enforcement, which is PostgreSQL's ordering.
//!
//! Validation mirrors PostgreSQL's `transformGenerationExpr` rules, with the
//! SQLSTATEs PostgreSQL uses (never one the sidecar router forwards):
//! * references only to columns of the same row (`42703` for an unknown one,
//!   `42P17` for a reference to another table or another generated column);
//! * no subqueries (`0A000`), aggregates (`42803`) or window functions
//!   (`42P20`);
//! * only immutable functions (`42P17`, "generation expression is not
//!   immutable").

use crate::relational::catalog::{Column, Table};
use crate::relational::{Catalog, FunctionVolatility, SqlValue};
use crate::sql::error::{Result, SqlError};
use crate::sql::exec::{Exec, Frame};
use crate::sql::names::{function_dispatch_name, ident_name};
use crate::sql::store::RowValues;
use sqlparser::ast::{
    AccessExpr, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, Subscript,
};
use std::collections::BTreeSet;

/// A table's parsed generation expressions, `(column, expr)` in column order.
/// Parsed once per statement and reused for every row it writes.
pub(crate) type GeneratedPlan = Vec<(String, Expr)>;

/// Built-in functions PostgreSQL marks STABLE or VOLATILE (anything that
/// reads the clock, a sequence, a random source, session state or a GUC).
/// They are rejected in generation expressions.
const NON_IMMUTABLE_BUILTINS: &[&str] = &[
    "now",
    "current_timestamp",
    "transaction_timestamp",
    "statement_timestamp",
    "clock_timestamp",
    "timeofday",
    "current_date",
    "current_time",
    "localtime",
    "localtimestamp",
    "current_schema",
    "current_schemas",
    "current_database",
    "current_catalog",
    "current_user",
    "current_role",
    "session_user",
    "user",
    "current_setting",
    "set_config",
    "random",
    "random_normal",
    "setseed",
    "nextval",
    "currval",
    "lastval",
    "setval",
    "gen_random_uuid",
    "gen_random_bytes",
    "gen_salt",
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v4",
    "uuidv4",
    "uuidv7",
    "txid_current",
    "pg_backend_pid",
    "pg_postmaster_start_time",
    "pg_sleep",
    "version",
    "age",
];

/// Text-search functions that are only immutable in their explicit-config
/// form: the one-argument form reads `default_text_search_config` (STABLE).
const CONFIG_DEPENDENT_FTS: &[&str] = &[
    "to_tsvector",
    "to_tsquery",
    "plainto_tsquery",
    "phraseto_tsquery",
    "websearch_to_tsquery",
];

fn not_immutable() -> SqlError {
    SqlError::InvalidObjectDefinition("generation expression is not immutable".into())
}

/// Use the same qualified dispatch name as expression evaluation.
fn function_name(f: &sqlparser::ast::Function) -> String {
    function_dispatch_name(&f.name)
}

fn function_arg_count(f: &sqlparser::ast::Function) -> usize {
    match &f.args {
        FunctionArguments::List(l) => l.args.len(),
        _ => 0,
    }
}

/// Scalar builtins known to be independent of session state, drawn from
/// `funcs::call_scalar` (including md5, whose evaluation is unsupported).
/// Keep this allowlist aligned with that dispatch; unclassified
/// functions must not silently become valid generation expressions.
pub(crate) fn immutable_builtin(name: &str) -> bool {
    matches!(
        name,
        "upper"
            | "lower"
            | "length"
            | "char_length"
            | "character_length"
            | "octet_length"
            | "trim"
            | "btrim"
            | "ltrim"
            | "rtrim"
            | "reverse"
            | "md5"
            | "substr"
            | "substring"
            | "replace"
            | "concat"
            | "concat_ws"
            | "left"
            | "right"
            | "coalesce"
            | "nullif"
            | "greatest"
            | "least"
            | "abs"
            | "ceil"
            | "ceiling"
            | "floor"
            | "sign"
            | "trunc"
            | "round"
            | "sqrt"
            | "power"
            | "pow"
            | "mod"
            | "array_length"
            | "array_to_string"
            | "cardinality"
            | "pg_encoding_to_char"
            | "to_tsvector"
            | "to_tsquery"
            | "plainto_tsquery"
            | "ts_rank"
            | "numnode"
            | "strip"
    )
}

/// Pre-order walk over an expression tree, mutably. `f` returns whether to
/// descend into the node's children. Subqueries are rejected (`0A000`), as
/// are expression forms this engine has no evaluator for.
fn walk_mut(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> Result<bool>) -> Result<()> {
    if !f(e)? {
        return Ok(());
    }
    let mut kids: Vec<&mut Expr> = Vec::new();
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::TypedString(_) => {}
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => {
            return Err(SqlError::FeatureNotSupported(
                "cannot use subquery in column generation expression".into(),
            ));
        }
        Expr::CompoundFieldAccess { root, access_chain } => {
            kids.push(root);
            for a in access_chain {
                // `.field` names are not column references.
                if let AccessExpr::Subscript(s) = a {
                    match s {
                        Subscript::Index { index } => kids.push(index),
                        Subscript::Slice {
                            lower_bound,
                            upper_bound,
                            stride,
                        } => {
                            kids.extend(lower_bound.iter_mut());
                            kids.extend(upper_bound.iter_mut());
                            kids.extend(stride.iter_mut());
                        }
                    }
                }
            }
        }
        Expr::JsonAccess { value, .. } => kids.push(value),
        Expr::IsFalse(x)
        | Expr::IsNotFalse(x)
        | Expr::IsTrue(x)
        | Expr::IsNotTrue(x)
        | Expr::IsNull(x)
        | Expr::IsNotNull(x)
        | Expr::IsUnknown(x)
        | Expr::IsNotUnknown(x)
        | Expr::Nested(x)
        | Expr::UnaryOp { expr: x, .. }
        | Expr::Cast { expr: x, .. }
        | Expr::Extract { expr: x, .. }
        | Expr::Ceil { expr: x, .. }
        | Expr::Floor { expr: x, .. }
        | Expr::Collate { expr: x, .. }
        | Expr::IsNormalized { expr: x, .. }
        | Expr::Prefixed { value: x, .. }
        | Expr::Named { expr: x, .. } => kids.push(x),
        Expr::IsDistinctFrom(a, b)
        | Expr::IsNotDistinctFrom(a, b)
        | Expr::BinaryOp {
            left: a, right: b, ..
        }
        | Expr::AnyOp {
            left: a, right: b, ..
        }
        | Expr::AllOp {
            left: a, right: b, ..
        }
        | Expr::Like {
            expr: a,
            pattern: b,
            ..
        }
        | Expr::ILike {
            expr: a,
            pattern: b,
            ..
        }
        | Expr::SimilarTo {
            expr: a,
            pattern: b,
            ..
        }
        | Expr::RLike {
            expr: a,
            pattern: b,
            ..
        }
        | Expr::AtTimeZone {
            timestamp: a,
            time_zone: b,
        }
        | Expr::Position { expr: a, r#in: b }
        | Expr::InUnnest {
            expr: a,
            array_expr: b,
            ..
        } => {
            kids.push(a);
            kids.push(b);
        }
        Expr::InList { expr, list, .. } => {
            kids.push(expr);
            kids.extend(list.iter_mut());
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            kids.push(expr);
            kids.push(low);
            kids.push(high);
        }
        Expr::Convert { expr, styles, .. } => {
            kids.push(expr);
            kids.extend(styles.iter_mut());
        }
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            kids.push(expr);
            kids.extend(substring_from.iter_mut().map(|b| b.as_mut()));
            kids.extend(substring_for.iter_mut().map(|b| b.as_mut()));
        }
        Expr::Trim {
            expr,
            trim_what,
            trim_characters,
            ..
        } => {
            kids.push(expr);
            kids.extend(trim_what.iter_mut().map(|b| b.as_mut()));
            if let Some(cs) = trim_characters {
                kids.extend(cs.iter_mut());
            }
        }
        Expr::Overlay {
            expr,
            overlay_what,
            overlay_from,
            overlay_for,
        } => {
            kids.push(expr);
            kids.push(overlay_what);
            kids.push(overlay_from);
            kids.extend(overlay_for.iter_mut().map(|b| b.as_mut()));
        }
        Expr::Function(func) => {
            if let FunctionArguments::Subquery(_) = &func.args {
                return Err(SqlError::FeatureNotSupported(
                    "cannot use subquery in column generation expression".into(),
                ));
            }
            if let FunctionArguments::List(list) = &mut func.args {
                for a in &mut list.args {
                    let arg = match a {
                        FunctionArg::Named { arg, .. }
                        | FunctionArg::ExprNamed { arg, .. }
                        | FunctionArg::Unnamed(arg) => arg,
                    };
                    if let FunctionArgExpr::Expr(x) = arg {
                        kids.push(x);
                    }
                }
            }
            if let Some(filter) = &mut func.filter {
                kids.push(filter);
            }
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            kids.extend(operand.iter_mut().map(|b| b.as_mut()));
            for w in conditions {
                kids.push(&mut w.condition);
                kids.push(&mut w.result);
            }
            kids.extend(else_result.iter_mut().map(|b| b.as_mut()));
        }
        Expr::Tuple(xs) => kids.extend(xs.iter_mut()),
        Expr::Array(a) => kids.extend(a.elem.iter_mut()),
        Expr::Interval(i) => kids.push(&mut i.value),
        other => {
            return Err(SqlError::FeatureNotSupported(format!(
                "expression not supported in column generation expression: {other}"
            )));
        }
    }
    for k in kids {
        walk_mut(k, f)?;
    }
    Ok(())
}

/// Validate a generation expression for column `self_col` of `table`
/// (`columns` is the table's full, final column list) and return its
/// canonical SQL text: column references are stored unqualified, so a table
/// rename never invalidates the stored expression.
pub(crate) fn validate_generation_expr(
    catalog: &Catalog,
    schema: &str,
    table: &str,
    columns: &[Column],
    self_col: &str,
    expr: &Expr,
) -> Result<String> {
    let mut e = expr.clone();
    walk_mut(&mut e, &mut |node| {
        match node {
            Expr::Identifier(id) => {
                let name = ident_name(id);
                check_column_ref(table, columns, self_col, &name)?;
            }
            Expr::CompoundIdentifier(parts) => {
                let names: Vec<String> = parts.iter().map(ident_name).collect();
                let (qual, col) = match names.as_slice() {
                    [t, c] => (t.clone(), c.clone()),
                    [s, t, c] if s == schema => (t.clone(), c.clone()),
                    _ => {
                        return Err(SqlError::InvalidObjectDefinition(format!(
                            "invalid column reference in column generation expression: {}",
                            names.join(".")
                        )));
                    }
                };
                if qual != table {
                    return Err(SqlError::InvalidObjectDefinition(format!(
                        "cannot reference table \"{qual}\" in column generation expression \
                         (only columns of the same row are allowed)"
                    )));
                }
                check_column_ref(table, columns, self_col, &col)?;
                // Canonical form: unqualified.
                let last = parts.last().cloned().unwrap_or_else(|| Ident::new(col));
                *node = Expr::Identifier(last);
                return Ok(false);
            }
            Expr::Function(func) => {
                let name = function_name(func);
                if let Some(err) = crate::sql::funcs::unsupported_fts_function(&name) {
                    return Err(err);
                }
                if func.over.is_some() {
                    return Err(SqlError::WindowingError(
                        "window functions are not allowed in column generation expressions".into(),
                    ));
                }
                if crate::sql::funcs::is_aggregate(&name)
                    || func.filter.is_some()
                    || !func.within_group.is_empty()
                {
                    return Err(SqlError::GroupingError(
                        "aggregate functions are not allowed in column generation expressions"
                            .into(),
                    ));
                }
                if NON_IMMUTABLE_BUILTINS.contains(&name.as_str())
                    || matches!(
                        name.as_str(),
                        "auth.uid"
                            | "auth.role"
                            | "auth.jwt"
                            | "guardian_fts_score"
                            | "guardian_fts_match"
                            | "ts_headline"
                    )
                    || name.starts_with("pg_advisory_")
                    || matches!(
                        name.as_str(),
                        "pg_notify"
                            | "pg_get_userbyid"
                            | "pg_table_is_visible"
                            | "pg_type_is_visible"
                            | "pg_function_is_visible"
                            | "pg_is_in_recovery"
                            | "has_schema_privilege"
                            | "has_table_privilege"
                            | "has_database_privilege"
                            | "has_column_privilege"
                            | "pg_get_expr"
                            | "pg_get_constraintdef"
                            | "pg_get_indexdef"
                            | "pg_get_viewdef"
                            | "pg_get_functiondef"
                            | "obj_description"
                            | "col_description"
                            | "shobj_description"
                            | "format_type"
                            | "to_char"
                    )
                {
                    return Err(not_immutable());
                }
                if CONFIG_DEPENDENT_FTS.contains(&name.as_str()) && function_arg_count(func) < 2 {
                    return Err(not_immutable());
                }
                // Match the evaluator's name-and-arity UDF resolution.
                if !immutable_builtin(&name) {
                    // Extension dispatch precedes UDF lookup. Its functions do
                    // not yet carry volatility metadata, so fail closed.
                    if crate::sql::ext::function_owner(&name).is_some() {
                        return Err(not_immutable());
                    }
                    if let Some(def) = catalog.find_function(None, &name, function_arg_count(func))
                    {
                        if def.volatility != FunctionVolatility::Immutable || def.returns_trigger {
                            return Err(not_immutable());
                        }
                    } else {
                        return Err(SqlError::UndefinedFunction(format!("{name}(...)")));
                    }
                }
            }
            Expr::Value(v) if matches!(v.value, sqlparser::ast::Value::Placeholder(_)) => {
                return Err(SqlError::InvalidObjectDefinition(
                    "there is no parameter in column generation expression".into(),
                ));
            }
            _ => {}
        }
        Ok(true)
    })?;
    let text = e.to_string();
    // The stored text must round-trip through the expression parser.
    crate::sql::parser::parse_expr(&text).map_err(|err| {
        SqlError::InvalidObjectDefinition(format!("invalid generation expression ({text}): {err}"))
    })?;
    Ok(text)
}

fn check_column_ref(table: &str, columns: &[Column], self_col: &str, name: &str) -> Result<()> {
    let Some(col) = columns.iter().find(|c| c.name == name) else {
        return Err(SqlError::UndefinedColumn(name.to_string()));
    };
    if col.name == self_col {
        return Err(SqlError::InvalidObjectDefinition(format!(
            "cannot use generated column \"{name}\" in column generation expression \
             (a generated column cannot reference itself)"
        )));
    }
    if col.generated.is_some() {
        return Err(SqlError::InvalidObjectDefinition(format!(
            "cannot use generated column \"{name}\" in column generation expression \
             (a generated column cannot reference another generated column; table \"{table}\")"
        )));
    }
    Ok(())
}

/// Validate every generated column of `table` against its final column list.
pub(crate) fn validate_table(catalog: &Catalog, table: &mut Table) -> Result<()> {
    let snapshot = table.columns.clone();
    for col in &mut table.columns {
        if let Some(text) = &col.generated {
            let expr = crate::sql::parser::parse_expr(text)?;
            col.generated = Some(validate_generation_expr(
                catalog,
                &table.schema,
                &table.name,
                &snapshot,
                &col.name,
                &expr,
            )?);
        }
    }
    Ok(())
}

/// Column names a stored generation expression references.
pub(crate) fn referenced_columns(text: &str) -> Result<BTreeSet<String>> {
    let mut e = crate::sql::parser::parse_expr(text)?;
    let mut out = BTreeSet::new();
    walk_mut(&mut e, &mut |node| {
        match node {
            Expr::Identifier(id) => {
                out.insert(ident_name(id));
            }
            Expr::CompoundIdentifier(parts) => {
                if let Some(last) = parts.last() {
                    out.insert(ident_name(last));
                }
            }
            _ => {}
        }
        Ok(true)
    })?;
    Ok(out)
}

/// Rewrite references to column `old` as `new` in a stored generation
/// expression (RENAME COLUMN).
pub(crate) fn rename_in_expr(text: &str, old: &str, new: &str) -> Result<String> {
    let mut e = crate::sql::parser::parse_expr(text)?;
    walk_mut(&mut e, &mut |node| {
        if let Expr::Identifier(id) = node
            && ident_name(id) == old
        {
            *node = Expr::Identifier(plain_ident(new));
        }
        Ok(true)
    })?;
    Ok(e.to_string())
}

/// An identifier for `name`, quoted only when PostgreSQL would need it.
fn plain_ident(name: &str) -> Ident {
    let simple = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if simple && !sqlparser::keywords::ALL_KEYWORDS.contains(&name.to_ascii_uppercase().as_str()) {
        Ident::new(name)
    } else {
        Ident::with_quote('"', name)
    }
}

/// Generated columns of `table` that reference `column`.
pub(crate) fn dependents_of(table: &Table, column: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for c in &table.columns {
        if let Some(text) = &c.generated
            && c.name != column
            && referenced_columns(text)?.contains(column)
        {
            out.push(c.name.clone());
        }
    }
    Ok(out)
}

/// `cannot insert a non-DEFAULT value into column "x"` (SQLSTATE 428C9).
pub(crate) fn insert_non_default(column: &str) -> SqlError {
    SqlError::GeneratedAlways(format!(
        "cannot insert a non-DEFAULT value into column \"{column}\" \
         (column \"{column}\" is a generated column)"
    ))
}

/// `column "x" can only be updated to DEFAULT` (SQLSTATE 428C9).
pub(crate) fn update_non_default(column: &str) -> SqlError {
    SqlError::GeneratedAlways(format!(
        "column \"{column}\" can only be updated to DEFAULT \
         (column \"{column}\" is a generated column)"
    ))
}

impl Exec {
    /// Parse `table`'s generation expressions once (empty when the table has
    /// no generated columns, which keeps every write path zero-cost).
    pub(crate) fn generated_plan(&self, table: &Table) -> Result<GeneratedPlan> {
        let mut plan = Vec::new();
        for c in &table.columns {
            if let Some(text) = &c.generated {
                plan.push((c.name.clone(), crate::sql::parser::parse_expr(text)?));
            }
        }
        Ok(plan)
    }

    /// Recompute every generated column of `values` from the row's other
    /// columns, coercing to the column type. Generated columns may only read
    /// non-generated columns, so evaluation order does not matter.
    pub(crate) fn apply_generated(
        &self,
        table: &Table,
        plan: &GeneratedPlan,
        values: &mut RowValues,
    ) -> Result<()> {
        if plan.is_empty() {
            return Ok(());
        }
        let schema = crate::sql::dml::table_schema(table, &table.name);
        let tuple = crate::sql::dml::row_tuple(table, values);
        let mut computed: Vec<(String, SqlValue)> = Vec::with_capacity(plan.len());
        for (col, expr) in plan {
            let frame = Frame {
                schema: &schema,
                row: &tuple,
            };
            let v = self.eval(expr, &[frame])?;
            computed.push((col.clone(), crate::sql::dml::coerce_to_col(v, table, col)?));
        }
        for (col, v) in computed {
            values.insert(col, v);
        }
        Ok(())
    }

    /// One-shot form of [`Exec::apply_generated`] for paths that write a
    /// single row (referential actions, `Database::patch_row`).
    pub(crate) fn compute_generated(
        &self,
        table: &Table,
        mut values: RowValues,
    ) -> Result<RowValues> {
        if table.columns.iter().all(|c| c.generated.is_none()) {
            return Ok(values);
        }
        let plan = self.generated_plan(table)?;
        self.apply_generated(table, &plan, &mut values)?;
        Ok(values)
    }
}
