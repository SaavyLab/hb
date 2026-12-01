use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
};

use anyhow::{bail, Context, Result};
use heck::ToSnakeCase;
use rusqlite::Connection;
use sqlparser::ast::{
    visit_expressions, visit_relations, AssignmentTarget, BinaryOperator, DataType, DoUpdate, Expr,
    FunctionArg, FunctionArgExpr, FunctionArguments, JoinOperator, LimitClause, ObjectName,
    OnConflict, OnConflictAction, OnInsert, Query as SqlQuery, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor, TableObject, TableWithJoins,
    UnaryOperator, Value, ValueWithSpan,
};

use super::{Cardinality, Column, Query, TypeSpec};

#[derive(Debug, Clone)]
struct SchemaColumn {
    declaration: String,
    nullable: bool,
}

type Catalog = BTreeMap<String, BTreeMap<String, SchemaColumn>>;

pub fn analyze_queries(connection: &Connection, queries: &mut [Query]) -> Result<()> {
    let catalog = load_catalog(connection)?;
    for query in queries {
        analyze_query(connection, &catalog, query)?;
    }
    Ok(())
}

fn analyze_query(connection: &Connection, catalog: &Catalog, query: &mut Query) -> Result<()> {
    infer_parameter_types(catalog, query)?;

    let statement = connection.prepare(&query.positional_sql).with_context(|| {
        format!(
            "{}: SQLite prepare failed: {}",
            query.context(),
            query.positional_sql
        )
    })?;
    let count = statement.column_count();
    match query.cardinality {
        Cardinality::Scalar if count != 1 => bail!(
            "{}: :scalar requires exactly one result column; observed {count}",
            query.context()
        ),
        Cardinality::One | Cardinality::Many if count == 0 => bail!(
            "{}: {:?} requires one or more result columns; observed 0",
            query.context(),
            query.cardinality
        ),
        Cardinality::Exec if count != 0 => bail!(
            "{}: :exec requires no result columns; observed {count}; SELECT and RETURNING statements need :one, :many, or :scalar",
            query.context()
        ),
        _ => {}
    }

    let basic = statement.columns();
    let metadata = statement.columns_with_metadata();
    let outer_join = has_outer_join(&query.statement);
    let scope = QueryScope::from_statement(catalog, &query.statement);
    let projected_exprs = projection_expressions(catalog, &scope, &query.statement);
    let mut columns = Vec::with_capacity(count);
    let mut rust_names = BTreeSet::new();

    for (index, (column, metadata)) in basic.iter().zip(metadata.iter()).enumerate() {
        let sql_name = metadata.name().to_owned();
        let rust_name = sql_name.to_snake_case();
        syn::parse_str::<syn::Ident>(&rust_name).map_err(|_| {
            anyhow::anyhow!(
                "{}: result column {index} `{sql_name}` is not a stable Rust identifier; add an SQL alias",
                query.context()
            )
        })?;
        if !rust_names.insert(rust_name.clone()) {
            bail!(
                "{}: result column `{sql_name}` collides on generated field `{rust_name}`",
                query.context()
            );
        }

        let explicit = query
            .explicit_columns
            .as_ref()
            .and_then(|items| items.get(index));
        if let Some(items) = &query.explicit_columns {
            if items.len() != count {
                bail!(
                    "{}: -- columns: count mismatch; expected {count}, observed {}",
                    query.context(),
                    items.len()
                );
            }
            if explicit.is_some_and(|item| item.name != sql_name) {
                bail!(
                    "{}: -- columns: name mismatch at index {index}; expected `{sql_name}`, observed `{}`",
                    query.context(),
                    explicit.unwrap().name
                );
            }
        }

        let declaration = column.decl_type().map(str::to_owned);
        let (rust_type, nullable) = if let Some(annotation) = explicit {
            (
                annotation.rust_type.clone(),
                type_is_option(&annotation.rust_type.syntax),
            )
        } else if let Some(declaration) = declaration.as_deref() {
            let base = map_declaration(declaration)
                .with_context(|| format!("{}: result column `{sql_name}`", query.context()))?;
            let nullable = outer_join
                || match (metadata.table_name(), metadata.origin_name()) {
                    (Some(table), Some(origin)) => catalog
                        .get(table)
                        .and_then(|columns| columns.get(origin))
                        .map(|column| column.nullable)
                        .unwrap_or(true),
                    _ => true,
                };
            let rust_type = if nullable {
                TypeSpec::option(base)?
            } else {
                TypeSpec::parse(base)?
            };
            (rust_type, nullable)
        } else if let Some(inferred) = projected_exprs
            .get(&index)
            .and_then(|expr| infer_expression(expr, &scope, outer_join).into_typed())
        {
            let rust_type = if inferred.nullable {
                TypeSpec::option(inferred.base)?
            } else {
                TypeSpec::parse(inferred.base)?
            };
            (rust_type, inferred.nullable)
        } else {
            bail!(
                "{}: result column `{sql_name}` is an expression or has unknown declaration type; add `-- columns: {sql_name} RustType`",
                query.context()
            );
        };

        columns.push(Column {
            sql_name,
            rust_name,
            rust_type,
            declaration,
            nullable,
        });
    }
    query.columns = columns;
    Ok(())
}

fn infer_parameter_types(catalog: &Catalog, query: &mut Query) -> Result<()> {
    let unresolved: BTreeSet<_> = query
        .parameters
        .iter()
        .filter(|parameter| parameter.rust_type.is_none())
        .map(|parameter| parameter.sql_name.clone())
        .collect();
    if unresolved.is_empty() {
        return Ok(());
    }

    let scope = QueryScope::from_statement(catalog, &query.statement);
    let mut candidates: BTreeMap<String, Vec<TypeSpec>> = BTreeMap::new();
    infer_insert(catalog, &query.statement, &mut candidates)?;
    infer_update(catalog, &query.statement, &mut candidates)?;
    infer_comparisons(&scope, &query.statement, &mut candidates)?;
    infer_limits(&query.statement, &mut candidates)?;
    let query_context = query.context();

    for parameter in &mut query.parameters {
        if parameter.rust_type.is_some() {
            continue;
        }
        let types = candidates.remove(&parameter.sql_name).unwrap_or_default();
        let unique: BTreeSet<_> = types.iter().map(|item| item.source.as_str()).collect();
        if unique.len() != 1 {
            bail!(
                "{}: parameter `{}` has ambiguous SQLite type inference ({:?}); add `-- params: {} RustType`",
                query_context,
                parameter.sql_name,
                unique,
                parameter.sql_name
            );
        }
        parameter.rust_type = types.into_iter().next();
    }
    Ok(())
}

fn infer_insert(
    catalog: &Catalog,
    statement: &Statement,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) -> Result<()> {
    let Statement::Insert(insert) = statement else {
        return Ok(());
    };
    let TableObject::TableName(table) = &insert.table else {
        return Ok(());
    };
    let table_name = table_name(table);

    if let Some(source) = &insert.source {
        if let SetExpr::Values(values) = source.body.as_ref() {
            for row in &values.rows {
                for (index, expression) in row.iter().enumerate() {
                    let Some(parameter) = placeholder(expression) else {
                        continue;
                    };
                    let Some(column) = insert.columns.get(index) else {
                        continue;
                    };
                    add_column_candidate(
                        catalog,
                        &table_name,
                        &column.value,
                        parameter,
                        candidates,
                    )?;
                }
            }
        }
    }

    if let Some(OnInsert::OnConflict(OnConflict {
        action: OnConflictAction::DoUpdate(DoUpdate { assignments, .. }),
        ..
    })) = &insert.on
    {
        for assignment in assignments {
            let Some(parameter) = placeholder(&assignment.value) else {
                continue;
            };
            let AssignmentTarget::ColumnName(column) = &assignment.target else {
                continue;
            };
            if let Some(column_name) = object_last(column) {
                add_column_candidate(catalog, &table_name, column_name, parameter, candidates)?;
            }
        }
    }

    Ok(())
}

fn infer_update(
    catalog: &Catalog,
    statement: &Statement,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) -> Result<()> {
    let Statement::Update {
        table, assignments, ..
    } = statement
    else {
        return Ok(());
    };
    let table_name = relation_name(&table.relation);
    let Some(table_name) = table_name else {
        return Ok(());
    };
    for assignment in assignments {
        let Some(parameter) = placeholder(&assignment.value) else {
            continue;
        };
        let AssignmentTarget::ColumnName(column) = &assignment.target else {
            continue;
        };
        if let Some(column_name) = object_last(column) {
            add_column_candidate(catalog, &table_name, column_name, parameter, candidates)?;
        }
    }
    Ok(())
}

fn infer_comparisons(
    scope: &QueryScope<'_>,
    statement: &Statement,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) -> Result<()> {
    let _ = visit_expressions(statement, |expression| {
        match expression {
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::Spaceship,
                right,
            } => {
                pair_comparison(scope, left, right, candidates);
            }
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
                pair_comparison(scope, left, right, candidates);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                pair_comparison(scope, expr, low, candidates);
                pair_comparison(scope, expr, high, candidates);
            }
            Expr::InList { expr, list, .. } => {
                for item in list {
                    pair_comparison(scope, expr, item, candidates);
                }
            }
            Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
                if let (Some(column), Some(parameter)) = (column_name(expr), placeholder(pattern)) {
                    let _ = add_comparison_candidate(scope, column, parameter, candidates);
                }
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    Ok(())
}

fn pair_comparison(
    scope: &QueryScope<'_>,
    left: &Expr,
    right: &Expr,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) {
    if let (Some(column), Some(parameter)) = (column_name(left), placeholder(right)) {
        let _ = add_comparison_candidate(scope, column, parameter, candidates);
    }
    if let (Some(parameter), Some(column)) = (placeholder(left), column_name(right)) {
        let _ = add_comparison_candidate(scope, column, parameter, candidates);
    }
}

fn infer_limits(
    statement: &Statement,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) -> Result<()> {
    let mut record = |expr: &Expr| -> Result<()> {
        if let Some(parameter) = placeholder(expr) {
            candidates
                .entry(parameter.to_owned())
                .or_default()
                .push(TypeSpec::parse("i64")?);
        }
        Ok(())
    };
    let mut visit_query =
        |query: &SqlQuery| -> Result<()> { collect_limit_candidates(query, &mut record) };
    match statement {
        Statement::Query(query) => visit_query(query)?,
        Statement::Insert(insert) => {
            if let Some(source) = &insert.source {
                visit_query(source)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn collect_limit_candidates(
    query: &SqlQuery,
    record: &mut impl FnMut(&Expr) -> Result<()>,
) -> Result<()> {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            collect_limit_candidates(&cte.query, record)?;
        }
    }
    if let Some(limit_clause) = &query.limit_clause {
        match limit_clause {
            LimitClause::LimitOffset { limit, offset, .. } => {
                if let Some(limit) = limit {
                    record(limit)?;
                }
                if let Some(offset) = offset {
                    record(&offset.value)?;
                }
            }
            LimitClause::OffsetCommaLimit { offset, limit } => {
                record(offset)?;
                record(limit)?;
            }
        }
    }
    match query.body.as_ref() {
        SetExpr::Query(inner) => collect_limit_candidates(inner, record)?,
        SetExpr::SetOperation { left, right, .. } => {
            collect_set_expr_limits(left, record)?;
            collect_set_expr_limits(right, record)?;
        }
        SetExpr::Select(select) => {
            for table in &select.from {
                collect_table_factor_limits(&table.relation, record)?;
                for join in &table.joins {
                    collect_table_factor_limits(&join.relation, record)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn collect_set_expr_limits(
    set_expr: &SetExpr,
    record: &mut impl FnMut(&Expr) -> Result<()>,
) -> Result<()> {
    match set_expr {
        SetExpr::Query(inner) => collect_limit_candidates(inner, record)?,
        SetExpr::SetOperation { left, right, .. } => {
            collect_set_expr_limits(left, record)?;
            collect_set_expr_limits(right, record)?;
        }
        SetExpr::Select(select) => {
            for table in &select.from {
                collect_table_factor_limits(&table.relation, record)?;
                for join in &table.joins {
                    collect_table_factor_limits(&join.relation, record)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn collect_table_factor_limits(
    factor: &TableFactor,
    record: &mut impl FnMut(&Expr) -> Result<()>,
) -> Result<()> {
    match factor {
        TableFactor::Derived { subquery, .. } => collect_limit_candidates(subquery, record)?,
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            collect_table_factor_limits(&table_with_joins.relation, record)?;
            for join in &table_with_joins.joins {
                collect_table_factor_limits(&join.relation, record)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn add_comparison_candidate(
    scope: &QueryScope<'_>,
    column: (&str, Option<&str>),
    parameter: &str,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) -> Result<()> {
    let (column_name, qualifier) = column;
    let Some(schema_column) = scope.resolve_column(qualifier, column_name) else {
        return Ok(());
    };
    add_schema_column_candidate(schema_column, parameter, candidates)
}

fn add_column_candidate(
    catalog: &Catalog,
    table: &str,
    column: &str,
    parameter: &str,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) -> Result<()> {
    let Some(schema_column) = catalog.get(table).and_then(|columns| columns.get(column)) else {
        return Ok(());
    };
    add_schema_column_candidate(schema_column, parameter, candidates)
}

fn add_schema_column_candidate(
    schema_column: &SchemaColumn,
    parameter: &str,
    candidates: &mut BTreeMap<String, Vec<TypeSpec>>,
) -> Result<()> {
    let base = map_declaration(&schema_column.declaration)?;
    let rust_type = if schema_column.nullable {
        TypeSpec::option(base)?
    } else {
        TypeSpec::parse(base)?
    };
    candidates
        .entry(parameter.to_owned())
        .or_default()
        .push(rust_type);
    Ok(())
}

struct QueryScope<'a> {
    catalog: &'a Catalog,
    relations: BTreeSet<String>,
    /// Table alias -> unique catalog table name (`None` marks an ambiguous alias).
    aliases: BTreeMap<String, Option<String>>,
}

impl<'a> QueryScope<'a> {
    fn from_statement(catalog: &'a Catalog, statement: &Statement) -> Self {
        let mut scope = Self {
            catalog,
            relations: BTreeSet::new(),
            aliases: BTreeMap::new(),
        };
        let _ = visit_relations(statement, |relation| {
            let name = table_name(relation);
            if catalog.contains_key(&name) {
                scope.relations.insert(name);
            }
            ControlFlow::<()>::Continue(())
        });
        scope.collect_statement_aliases(statement);
        scope
    }

    fn record_alias(&mut self, alias: &str, table: &str) {
        if !self.catalog.contains_key(table) {
            return;
        }
        match self.aliases.get_mut(alias) {
            Some(Some(existing)) if existing == table => {}
            Some(entry) => *entry = None,
            None => {
                self.aliases
                    .insert(alias.to_owned(), Some(table.to_owned()));
            }
        }
    }

    fn collect_statement_aliases(&mut self, statement: &Statement) {
        match statement {
            Statement::Query(query) => self.collect_query_aliases(query),
            Statement::Update { table, from, .. } => {
                self.collect_table_with_joins(table);
                if let Some(from) = from {
                    let tables = match from {
                        sqlparser::ast::UpdateTableFromKind::BeforeSet(tables)
                        | sqlparser::ast::UpdateTableFromKind::AfterSet(tables) => tables,
                    };
                    for table in tables {
                        self.collect_table_with_joins(table);
                    }
                }
            }
            Statement::Delete(delete) => {
                let tables = match &delete.from {
                    sqlparser::ast::FromTable::WithFromKeyword(tables)
                    | sqlparser::ast::FromTable::WithoutKeyword(tables) => tables,
                };
                for table in tables {
                    self.collect_table_with_joins(table);
                }
                if let Some(using) = &delete.using {
                    for table in using {
                        self.collect_table_with_joins(table);
                    }
                }
            }
            Statement::Insert(insert) => {
                if let (TableObject::TableName(name), Some(alias)) =
                    (&insert.table, &insert.table_alias)
                {
                    let actual = table_name(name);
                    self.record_alias(&alias.value, &actual);
                }
                if let Some(source) = &insert.source {
                    self.collect_query_aliases(source);
                }
            }
            _ => {}
        }
    }

    fn collect_query_aliases(&mut self, query: &SqlQuery) {
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                self.collect_query_aliases(&cte.query);
            }
        }
        self.collect_set_expr_aliases(query.body.as_ref());
    }

    fn collect_set_expr_aliases(&mut self, set_expr: &SetExpr) {
        match set_expr {
            SetExpr::Select(select) => {
                for table in &select.from {
                    self.collect_table_with_joins(table);
                }
            }
            SetExpr::Query(inner) => self.collect_query_aliases(inner),
            SetExpr::SetOperation { left, right, .. } => {
                self.collect_set_expr_aliases(left);
                self.collect_set_expr_aliases(right);
            }
            _ => {}
        }
    }

    fn collect_table_with_joins(&mut self, table: &TableWithJoins) {
        self.collect_table_factor(&table.relation);
        for join in &table.joins {
            self.collect_table_factor(&join.relation);
        }
    }

    fn collect_table_factor(&mut self, factor: &TableFactor) {
        match factor {
            TableFactor::Table {
                name,
                alias: Some(alias),
                ..
            } => {
                let actual = table_name(name);
                self.record_alias(&alias.name.value, &actual);
            }
            TableFactor::Derived { subquery, .. } => self.collect_query_aliases(subquery),
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => self.collect_table_with_joins(table_with_joins),
            _ => {}
        }
    }

    fn resolve_table<'b>(&'b self, qualifier: &'b str) -> Option<&'b str> {
        if let Some(mapped) = self.aliases.get(qualifier) {
            return mapped.as_deref();
        }
        self.catalog.contains_key(qualifier).then_some(qualifier)
    }

    fn resolve_column(
        &self,
        qualifier: Option<&str>,
        column_name: &str,
    ) -> Option<&'a SchemaColumn> {
        if let Some(qualifier) = qualifier {
            let table = self.resolve_table(qualifier)?;
            return self.catalog.get(table)?.get(column_name);
        }
        let mut matched = None;
        for table in &self.relations {
            if let Some(col) = self
                .catalog
                .get(table)
                .and_then(|cols| cols.get(column_name))
            {
                if matched.is_some() {
                    return None;
                }
                matched = Some(col);
            }
        }
        matched
    }
}

#[derive(Debug, Clone, Copy)]
struct InferredExpr {
    base: Option<&'static str>,
    nullable: bool,
}

struct TypedExpr {
    base: &'static str,
    nullable: bool,
}

impl InferredExpr {
    const UNKNOWN_NULLABLE: Self = Self {
        base: None,
        nullable: true,
    };

    fn typed(base: &'static str, nullable: bool) -> Self {
        Self {
            base: Some(base),
            nullable,
        }
    }

    fn into_typed(self) -> Option<TypedExpr> {
        self.base.map(|base| TypedExpr {
            base,
            nullable: self.nullable,
        })
    }
}

fn projection_expressions<'a>(
    catalog: &Catalog,
    scope: &QueryScope<'_>,
    statement: &'a Statement,
) -> BTreeMap<usize, &'a Expr> {
    let (items, single_table): (&[SelectItem], Option<&str>) = match statement {
        Statement::Query(query) => match query.body.as_ref() {
            SetExpr::Select(select) => {
                let single = if select.from.len() == 1 && select.from[0].joins.is_empty() {
                    match &select.from[0].relation {
                        TableFactor::Table { name, .. } => {
                            let actual = table_name(name);
                            catalog
                                .contains_key(&actual)
                                .then_some(catalog.get_key_value(&actual).map(|(k, _)| k.as_str()))
                                .flatten()
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                (&select.projection, single)
            }
            _ => return BTreeMap::new(),
        },
        Statement::Insert(insert) => {
            let Some(returning) = insert.returning.as_deref() else {
                return BTreeMap::new();
            };
            let single = match &insert.table {
                TableObject::TableName(name) => {
                    let actual = table_name(name);
                    catalog.get_key_value(&actual).map(|(k, _)| k.as_str())
                }
                _ => None,
            };
            (returning, single)
        }
        Statement::Update {
            table, returning, ..
        } => {
            let Some(returning) = returning.as_deref() else {
                return BTreeMap::new();
            };
            let single = relation_name(&table.relation)
                .and_then(|actual| catalog.get_key_value(&actual).map(|(k, _)| k.as_str()));
            (returning, single)
        }
        Statement::Delete(delete) => {
            let Some(returning) = delete.returning.as_deref() else {
                return BTreeMap::new();
            };
            let tables = match &delete.from {
                sqlparser::ast::FromTable::WithFromKeyword(tables)
                | sqlparser::ast::FromTable::WithoutKeyword(tables) => tables,
            };
            let single = if tables.len() == 1 && tables[0].joins.is_empty() {
                relation_name(&tables[0].relation)
                    .and_then(|actual| catalog.get_key_value(&actual).map(|(k, _)| k.as_str()))
            } else {
                None
            };
            (returning, single)
        }
        _ => return BTreeMap::new(),
    };

    let mut map = BTreeMap::new();
    let mut index = 0usize;
    for item in items {
        match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                map.insert(index, expr);
                index += 1;
            }
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(obj), _) => {
                let qualifier = table_name(obj);
                let Some(table) = scope.resolve_table(&qualifier) else {
                    break;
                };
                let Some(cols) = catalog.get(table) else {
                    break;
                };
                index += cols.len();
            }
            SelectItem::Wildcard(_) => {
                let Some(table) = single_table else {
                    break;
                };
                let Some(cols) = catalog.get(table) else {
                    break;
                };
                index += cols.len();
            }
            _ => break,
        }
    }
    map
}

fn infer_expression(expr: &Expr, scope: &QueryScope<'_>, outer_join: bool) -> InferredExpr {
    match expr {
        Expr::Nested(inner) => infer_expression(inner, scope, outer_join),
        Expr::Value(ValueWithSpan { value, .. }) => infer_value(value),
        Expr::UnaryOp {
            op: UnaryOperator::Plus | UnaryOperator::Minus,
            expr,
        } => {
            let inner = infer_expression(expr, scope, outer_join);
            match inner.base {
                Some("i64" | "f64") => inner,
                _ => InferredExpr {
                    base: None,
                    nullable: inner.nullable,
                },
            }
        }
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            let Some((col, qualifier)) = column_name(expr) else {
                return InferredExpr::UNKNOWN_NULLABLE;
            };
            let Some(schema_col) = scope.resolve_column(qualifier, col) else {
                return InferredExpr::UNKNOWN_NULLABLE;
            };
            let nullable = outer_join || schema_col.nullable;
            match map_declaration(&schema_col.declaration) {
                Ok(base) => InferredExpr::typed(base, nullable),
                Err(_) => InferredExpr {
                    base: None,
                    nullable,
                },
            }
        }
        Expr::Cast {
            expr, data_type, ..
        } => {
            let inner = infer_expression(expr, scope, outer_join);
            InferredExpr {
                base: map_cast_type(data_type),
                nullable: inner.nullable,
            }
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply,
            right,
        } => {
            let l = infer_expression(left, scope, outer_join);
            let r = infer_expression(right, scope, outer_join);
            let nullable = l.nullable || r.nullable;
            let base = match (l.base, r.base) {
                (Some("i64"), Some("i64")) => Some("i64"),
                (Some("f64"), Some("f64"))
                | (Some("i64"), Some("f64"))
                | (Some("f64"), Some("i64")) => Some("f64"),
                _ => None,
            };
            InferredExpr { base, nullable }
        }
        Expr::Function(func) => infer_function(func, scope, outer_join),
        Expr::Case {
            conditions,
            else_result,
            ..
        } => {
            if conditions.is_empty() {
                return InferredExpr::UNKNOWN_NULLABLE;
            }
            let mut branches =
                Vec::with_capacity(conditions.len() + usize::from(else_result.is_some()));
            for when in conditions {
                branches.push((
                    is_null_literal(&when.result),
                    infer_expression(&when.result, scope, outer_join),
                ));
            }
            if let Some(else_expr) = else_result {
                branches.push((
                    is_null_literal(else_expr),
                    infer_expression(else_expr, scope, outer_join),
                ));
            }
            let nullable = else_result.is_none() || branches.iter().any(|(_, b)| b.nullable);
            let base = unify_branch_bases(&branches);
            InferredExpr { base, nullable }
        }
        _ => InferredExpr::UNKNOWN_NULLABLE,
    }
}

fn infer_value(value: &Value) -> InferredExpr {
    match value {
        Value::Null => InferredExpr::UNKNOWN_NULLABLE,
        Value::Number(raw, _) => {
            if !raw.contains('.')
                && !raw.contains('e')
                && !raw.contains('E')
                && raw.parse::<i64>().is_ok()
            {
                InferredExpr::typed("i64", false)
            } else if raw.parse::<f64>().is_ok() {
                InferredExpr::typed("f64", false)
            } else {
                InferredExpr {
                    base: None,
                    nullable: false,
                }
            }
        }
        Value::SingleQuotedString(_) | Value::DoubleQuotedString(_) => {
            InferredExpr::typed("String", false)
        }
        Value::Boolean(_) => InferredExpr::typed("bool", false),
        Value::HexStringLiteral(_) => InferredExpr::typed("Vec<u8>", false),
        _ => InferredExpr::UNKNOWN_NULLABLE,
    }
}

fn infer_function(
    func: &sqlparser::ast::Function,
    scope: &QueryScope<'_>,
    outer_join: bool,
) -> InferredExpr {
    // Window functions (OVER (...)) stay conservatively annotated.
    if func.over.is_some() || func.name.0.len() != 1 {
        return InferredExpr::UNKNOWN_NULLABLE;
    }
    let Some(name) = object_last(&func.name) else {
        return InferredExpr::UNKNOWN_NULLABLE;
    };
    let upper = name.to_ascii_uppercase();
    let args: Vec<&Expr> = match &func.args {
        FunctionArguments::List(list) => list
            .args
            .iter()
            .filter_map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                | FunctionArg::Named {
                    arg: FunctionArgExpr::Expr(e),
                    ..
                } => Some(e),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };

    match upper.as_str() {
        "COUNT" => InferredExpr::typed("i64", false),
        "TOTAL" => InferredExpr::typed("f64", false),
        "AVG" => InferredExpr::typed("f64", true),
        "GROUP_CONCAT" => InferredExpr::typed("String", true),
        "SUM" => {
            let [arg] = args.as_slice() else {
                return InferredExpr::UNKNOWN_NULLABLE;
            };
            let inner = infer_expression(arg, scope, outer_join);
            match inner.base {
                Some("i64") => InferredExpr::typed("i64", true),
                Some("f64") => InferredExpr::typed("f64", true),
                _ => InferredExpr::UNKNOWN_NULLABLE,
            }
        }
        "MIN" | "MAX" => match args.as_slice() {
            [arg] => {
                // Single-argument aggregate MIN/MAX returns NULL on empty input.
                let inner = infer_expression(arg, scope, outer_join);
                InferredExpr {
                    base: inner.base,
                    nullable: true,
                }
            }
            many if many.len() >= 2 => {
                // Multi-argument scalar MIN/MAX returns NULL if any argument is NULL.
                let inferred: Vec<_> = many
                    .iter()
                    .map(|e| (is_null_literal(e), infer_expression(e, scope, outer_join)))
                    .collect();
                let nullable = inferred.iter().any(|(_, b)| b.nullable);
                let base = unify_branch_bases(&inferred);
                InferredExpr { base, nullable }
            }
            _ => InferredExpr::UNKNOWN_NULLABLE,
        },
        "COALESCE" | "IFNULL" => {
            if args.is_empty() {
                return InferredExpr::UNKNOWN_NULLABLE;
            }
            let inferred: Vec<_> = args
                .iter()
                .map(|e| (is_null_literal(e), infer_expression(e, scope, outer_join)))
                .collect();
            let nullable = inferred.iter().all(|(_, b)| b.nullable);
            let base = unify_branch_bases(&inferred);
            InferredExpr { base, nullable }
        }
        _ => InferredExpr::UNKNOWN_NULLABLE,
    }
}

fn is_null_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_null_literal(inner),
        Expr::Value(ValueWithSpan {
            value: Value::Null, ..
        }) => true,
        _ => false,
    }
}

fn unify_branch_bases(branches: &[(bool, InferredExpr)]) -> Option<&'static str> {
    let mut agreed: Option<&'static str> = None;
    for &(is_null, inferred) in branches {
        if is_null {
            continue;
        }
        let base = inferred.base?;
        match agreed {
            None => agreed = Some(base),
            Some(existing) if existing == base => {}
            Some(_) => return None,
        }
    }
    agreed
}

fn map_cast_type(data_type: &DataType) -> Option<&'static str> {
    match data_type {
        DataType::Int(_)
        | DataType::Integer(_)
        | DataType::BigInt(_)
        | DataType::SmallInt(_)
        | DataType::TinyInt(_)
        | DataType::MediumInt(_)
        | DataType::Int2(_)
        | DataType::Int4(_)
        | DataType::Int8(_)
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64 => Some("i64"),
        DataType::Real
        | DataType::Float(_)
        | DataType::Float4
        | DataType::Float8
        | DataType::Float64
        | DataType::Double(_)
        | DataType::DoublePrecision => Some("f64"),
        DataType::Text
        | DataType::Varchar(_)
        | DataType::Char(_)
        | DataType::Character(_)
        | DataType::Clob(_)
        | DataType::String(_) => Some("String"),
        DataType::Blob(_) | DataType::Binary(_) | DataType::Varbinary(_) | DataType::Bytea => {
            Some("Vec<u8>")
        }
        DataType::Custom(name, _) => {
            let upper = name.to_string().to_ascii_uppercase();
            if upper.contains("INT") {
                Some("i64")
            } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
                Some("String")
            } else if upper.contains("BLOB") {
                Some("Vec<u8>")
            } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
                Some("f64")
            } else {
                None
            }
        }
        _ => None,
    }
}

fn load_catalog(connection: &Connection) -> Result<Catalog> {
    let mut tables = connection.prepare(
        "SELECT name FROM sqlite_schema WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let names = tables
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut catalog = Catalog::new();
    for table in names {
        let escaped = table.replace('"', "\"\"");
        let mut statement = connection.prepare(&format!("PRAGMA table_info(\"{escaped}\")"))?;
        let rows = statement.query_map([], |row| {
            let name: String = row.get(1)?;
            let declaration: String = row.get(2)?;
            let not_null: bool = row.get(3)?;
            let primary_key: i64 = row.get(5)?;
            Ok((
                name,
                SchemaColumn {
                    declaration,
                    nullable: !not_null && primary_key == 0,
                },
            ))
        })?;
        catalog.insert(table, rows.collect::<rusqlite::Result<_>>()?);
    }
    Ok(catalog)
}

fn map_declaration(declaration: &str) -> Result<&'static str> {
    let upper = declaration.trim().to_ascii_uppercase();
    if upper.contains("BOOL") {
        Ok("bool")
    } else if upper.contains("INT") {
        Ok("i64")
    } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
        Ok("String")
    } else if upper.contains("BLOB") {
        Ok("Vec<u8>")
    } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
        Ok("f64")
    } else {
        bail!(
            "SQLite declaration `{declaration}` has no strict built-in Rust mapping; annotate the parameter or result (NUMERIC, DATE, DATETIME, JSON, and custom declarations require annotations)"
        )
    }
}

fn placeholder(expression: &Expr) -> Option<&str> {
    match expression {
        Expr::Value(ValueWithSpan {
            value: Value::Placeholder(value),
            ..
        }) => value.strip_prefix(':'),
        _ => None,
    }
}

fn column_name(expression: &Expr) -> Option<(&str, Option<&str>)> {
    match expression {
        Expr::Identifier(identifier) => Some((&identifier.value, None)),
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => Some((
            &parts.last()?.value,
            Some(&parts.get(parts.len() - 2)?.value),
        )),
        _ => None,
    }
}

fn table_name(name: &ObjectName) -> String {
    name.to_string()
        .split('.')
        .next_back()
        .unwrap_or_default()
        .trim_matches('"')
        .to_owned()
}

fn object_last(name: &ObjectName) -> Option<&str> {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .map(|ident| ident.value.as_str())
}

fn relation_name(relation: &sqlparser::ast::TableFactor) -> Option<String> {
    match relation {
        sqlparser::ast::TableFactor::Table { name, .. } => Some(table_name(name)),
        _ => None,
    }
}

fn type_is_option(rust_type: &syn::Type) -> bool {
    matches!(rust_type, syn::Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "Option"))
}

fn has_outer_join(statement: &Statement) -> bool {
    let Statement::Query(query) = statement else {
        return false;
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    select
        .from
        .iter()
        .flat_map(|table| &table.joins)
        .any(|join| {
            matches!(
                join.join_operator,
                JoinOperator::Left(_)
                    | JoinOperator::LeftOuter(_)
                    | JoinOperator::Right(_)
                    | JoinOperator::RightOuter(_)
                    | JoinOperator::FullOuter(_)
                    | JoinOperator::OuterApply
            )
        })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tempfile::NamedTempFile;

    use crate::query::parse_query_file;

    use super::*;

    fn analyze(sql: &str, query: &str) -> Result<Vec<Query>> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(sql)?;
        let mut file = NamedTempFile::new()?;
        file.write_all(query.as_bytes())?;
        let mut queries = parse_query_file(file.path())?;
        analyze_queries(&connection, &mut queries)?;
        Ok(queries)
    }

    #[test]
    fn maps_declarations_and_nullability() {
        let queries = analyze(
            "CREATE TABLE value_types(id INTEGER PRIMARY KEY, text_value TEXT NOT NULL, real_value REAL NOT NULL, blob_value BLOB, bool_value BOOL NOT NULL);",
            "-- name: Values :many\nSELECT id, text_value, real_value, blob_value, bool_value FROM value_types;",
        ).unwrap();
        let types = queries[0]
            .columns
            .iter()
            .map(|column| column.rust_type.source.as_str())
            .collect::<Vec<_>>();
        assert_eq!(types, ["i64", "String", "f64", "Option<Vec<u8>>", "bool"]);
    }

    #[test]
    fn preparation_errors_are_fatal() {
        let error = analyze("", "-- name: Missing :many\nSELECT id FROM absent;").unwrap_err();
        assert!(format!("{error:#}").contains("SQLite prepare failed"));
    }

    #[test]
    fn missing_columns_are_fatal() {
        let error = analyze(
            "CREATE TABLE present(id INTEGER);",
            "-- name: MissingColumn :many\nSELECT absent FROM present;",
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("SQLite prepare failed"));
    }

    #[test]
    fn unprovable_expressions_require_columns_annotations() {
        // Division can return NULL on zero, scalar functions aren't mapped,
        // NUMERIC/BOOLEAN casts aren't strict affinities, and window functions stay explicit.
        for sql in [
            "-- name: Div :scalar\nSELECT id / 2 AS half FROM t;",
            "-- name: Lower :scalar\nSELECT lower(name) AS lower_name FROM t;",
            "-- name: CastNumeric :scalar\nSELECT CAST(id AS NUMERIC) AS num FROM t;",
            "-- name: CastBool :scalar\nSELECT CAST(id AS BOOLEAN) AS flag FROM t;",
            "-- name: WindowCount :scalar\nSELECT count(*) OVER () AS total FROM t;",
            "-- name: CoalesceUnknown :scalar\nSELECT coalesce(lower(name), 'x') AS v FROM t;",
        ] {
            assert!(
                analyze(
                    "CREATE TABLE t(id INTEGER NOT NULL, name TEXT NOT NULL);",
                    sql
                )
                .is_err(),
                "expected annotation error for:\n{sql}"
            );
        }
        assert!(analyze(
            "CREATE TABLE t(id INTEGER NOT NULL, name TEXT NOT NULL);",
            "-- name: Lower :scalar\n-- columns: lower_name String\nSELECT lower(name) AS lower_name FROM t;"
        )
        .is_ok());
    }

    #[test]
    fn infers_strict_aggregates_casts_coalesce_arithmetic_case_and_literals() {
        let schema = "
            CREATE TABLE events (
                id INTEGER PRIMARY KEY,
                tool TEXT NOT NULL,
                session_id TEXT NOT NULL,
                a INTEGER NOT NULL,
                b INTEGER NOT NULL,
                cost REAL,
                note TEXT
            );
        ";
        let queries = analyze(
            schema,
            "
-- name: Summary :many
SELECT
    tool,
    COUNT(*) AS row_count,
    COUNT(DISTINCT session_id) AS sessions,
    CAST(COALESCE(SUM(a), 0) AS INTEGER) AS sum_a,
    COALESCE(SUM(a + b), 0) AS sum_ab,
    SUM(cost) AS cost_sum,
    TOTAL(cost) AS cost_total,
    AVG(a) AS avg_a,
    MIN(a) AS min_a,
    MAX(note) AS max_note,
    GROUP_CONCAT(tool) AS tools_csv,
    CAST(note AS TEXT) AS nullable_cast,
    CAST(COALESCE(note, 'none') AS TEXT) AS nonnull_cast,
    CASE WHEN a > 0 THEN 'pos' ELSE 'nonpos' END AS sign_label,
    CASE WHEN a > 0 THEN 1 END AS maybe_one,
    42 AS answer,
    -3.5 AS neg_real,
    X'deadbeef' AS magic
FROM events
GROUP BY tool;
            ",
        )
        .unwrap();
        let types = queries[0]
            .columns
            .iter()
            .map(|c| (c.sql_name.as_str(), c.rust_type.source.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            [
                ("tool", "String"),
                ("row_count", "i64"),
                ("sessions", "i64"),
                ("sum_a", "i64"),
                ("sum_ab", "i64"),
                ("cost_sum", "Option<f64>"),
                ("cost_total", "f64"),
                ("avg_a", "Option<f64>"),
                ("min_a", "Option<i64>"),
                ("max_note", "Option<String>"),
                ("tools_csv", "Option<String>"),
                ("nullable_cast", "Option<String>"),
                ("nonnull_cast", "String"),
                ("sign_label", "String"),
                ("maybe_one", "Option<i64>"),
                ("answer", "i64"),
                ("neg_real", "f64"),
                ("magic", "Vec<u8>"),
            ]
        );
    }

    #[test]
    fn outer_join_propagates_to_inferred_expressions_except_non_null_guarantees() {
        let queries = analyze(
            "CREATE TABLE a(id INTEGER PRIMARY KEY); CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER NOT NULL, n INTEGER NOT NULL);",
            "-- name: Q :many\nSELECT COUNT(b.id) AS cnt, COALESCE(b.n, 0) AS safe_n, CAST(b.n AS TEXT) AS maybe_text FROM a LEFT JOIN b ON b.a_id = a.id GROUP BY a.id;",
        )
        .unwrap();
        let types = queries[0]
            .columns
            .iter()
            .map(|c| c.rust_type.source.as_str())
            .collect::<Vec<_>>();
        assert_eq!(types, ["i64", "i64", "Option<String>"]);
    }

    #[test]
    fn infers_aliases_between_in_like_limit_offset_and_on_conflict_parameters() {
        let schema = "
            CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER NOT NULL);
            CREATE TABLE posts (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, title TEXT NOT NULL);
        ";
        let queries = analyze(
            schema,
            "
-- name: Search :many
SELECT p.id, p.title
FROM posts p
JOIN users u ON u.id = p.user_id
WHERE u.id = :user_id
  AND u.age BETWEEN :min_age AND :max_age
  AND p.title LIKE :pattern
  AND u.name IN (:name_a, :name_b)
LIMIT :limit OFFSET :offset;

-- name: UpsertUser :exec
INSERT INTO users(id, name, age) VALUES (:id, :name, :age)
ON CONFLICT(id) DO UPDATE SET name = :new_name, age = excluded.age;
            ",
        )
        .unwrap();
        let search_params = queries[0]
            .parameters
            .iter()
            .map(|p| {
                (
                    p.sql_name.as_str(),
                    p.rust_type.as_ref().unwrap().source.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            search_params,
            [
                ("user_id", "i64"),
                ("min_age", "i64"),
                ("max_age", "i64"),
                ("pattern", "String"),
                ("name_a", "String"),
                ("name_b", "String"),
                ("limit", "i64"),
                ("offset", "i64"),
            ]
        );
        let upsert_params = queries[1]
            .parameters
            .iter()
            .map(|p| {
                (
                    p.sql_name.as_str(),
                    p.rust_type.as_ref().unwrap().source.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            upsert_params,
            [
                ("id", "i64"),
                ("name", "String"),
                ("age", "i64"),
                ("new_name", "String"),
            ]
        );
    }

    #[test]
    fn explicit_columns_must_match_metadata_and_fields_must_be_unique() {
        assert!(analyze(
            "CREATE TABLE t(id INTEGER);",
            "-- name: Count :scalar\n-- columns: wrong i64\nSELECT count(*) AS count FROM t;",
        )
        .is_err());
        assert!(analyze(
            "CREATE TABLE t(id INTEGER);",
            "-- name: Collision :many\nSELECT id AS foo_bar, id AS fooBar FROM t;",
        )
        .is_err());
    }

    #[test]
    fn infers_insert_update_and_comparison_parameters() {
        let queries = analyze(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, payload BLOB NOT NULL);",
            "-- name: Insert :exec\nINSERT INTO t(id, name, payload) VALUES (:id, :name, :payload);\n-- name: Update :exec\nUPDATE t SET name = :name WHERE id = :id;",
        ).unwrap();
        assert_eq!(
            queries[0].parameters[0].rust_type.as_ref().unwrap().source,
            "i64"
        );
        assert_eq!(
            queries[0].parameters[1].rust_type.as_ref().unwrap().source,
            "Option<String>"
        );
        assert_eq!(
            queries[1].parameters[1].rust_type.as_ref().unwrap().source,
            "i64"
        );
    }

    #[test]
    fn unknown_declarations_and_ambiguous_parameters_fail() {
        assert!(analyze(
            "CREATE TABLE t(value JSON);",
            "-- name: Q :many\nSELECT value FROM t;"
        )
        .is_err());
        assert!(analyze(
            "CREATE TABLE t(id INTEGER);",
            "-- name: Q :scalar\n-- columns: value i64\nSELECT :value AS value;"
        )
        .is_err());
    }

    #[test]
    fn primary_keys_are_non_null_and_outer_joins_are_conservative() {
        let queries = analyze(
            "CREATE TABLE a(id INTEGER PRIMARY KEY); CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER NOT NULL);",
            "-- name: Q :many\nSELECT a.id AS a_id, b.id AS b_id FROM a LEFT JOIN b ON b.a_id = a.id;",
        ).unwrap();
        assert_eq!(queries[0].columns[0].rust_type.source, "Option<i64>");
        assert_eq!(queries[0].columns[1].rust_type.source, "Option<i64>");
    }

    #[test]
    fn invalid_sql_variants_fail() {
        assert!(analyze(
            "CREATE TABLE t(id INTEGER);",
            "-- name: Returning :exec\nINSERT INTO t(id) VALUES (1) RETURNING id;",
        )
        .is_err());
        assert!(analyze(
            "CREATE TABLE t(id INTEGER);",
            "-- name: Q :exec\nSELECT id FROM t;"
        )
        .is_err());
        assert!(analyze(
            "CREATE TABLE t(id INTEGER);",
            "-- name: Q :one\nDELETE FROM t;"
        )
        .is_err());
    }
}
