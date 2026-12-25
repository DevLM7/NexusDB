use crate::catalog::{Catalog, Row, Table, successor};
use crate::error::{Error, Result, corrupt};
use crate::expr::{Expr, Field, ident, name, unsupported};
use crate::storage::{PageId, Pages};
use crate::value::{Type, Value};
use crate::{Options, btree, heap};
use sqlparser::ast::{
    self, BinaryOperator as Bin, Expr as Ast, GroupByExpr, JoinConstraint, JoinOperator, Query,
    Select, SelectItem, SetExpr, TableFactor,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

const WORK_BYTES: usize = 32 * 1024 * 1024;
const RESULT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Work {
    rows: usize,
    bytes: usize,
}

impl Work {
    pub fn visit(&mut self, options: &Options) -> Result<()> {
        self.rows += 1;
        if self.rows > options.max_work_rows {
            return Err(Error::Limit("query row work"));
        }
        Ok(())
    }

    pub fn keep(&mut self, row: &[Value]) -> Result<()> {
        self.bytes = self.bytes.saturating_add(row_bytes(row));
        if self.bytes > WORK_BYTES {
            return Err(Error::Limit("intermediate query bytes"));
        }
        Ok(())
    }
}

fn row_bytes(row: &[Value]) -> usize {
    std::mem::size_of_val(row)
        + row
            .iter()
            .map(|value| match value {
                Value::Text(s) => s.len(),
                Value::Blob(b) => b.len(),
                _ => 0,
            })
            .sum::<usize>()
}

pub(crate) fn limit_results(options: &Options, rows: &[Row]) -> Result<()> {
    if rows.len() > options.max_result_rows
        || rows.iter().map(|row| row_bytes(row)).sum::<usize>() > RESULT_BYTES
    {
        return Err(Error::Limit(
            "result size; use a smaller LIMIT or projection",
        ));
    }
    Ok(())
}

#[derive(Debug)]
enum Access {
    Seq {
        estimate: Option<usize>,
    },
    Index {
        name: String,
        root: PageId,
        lower: Vec<u8>,
        upper: Option<Vec<u8>>,
        estimate: Option<usize>,
    },
}

impl Access {
    fn plan(table: &Table, predicate: Option<&Expr>) -> Self {
        let sequential = Self::Seq {
            estimate: table.stats.as_ref().map(|stats| stats.rows),
        };
        let Some(predicate) = predicate else {
            return sequential;
        };
        let mut comparisons = Vec::new();
        collect_comparisons(predicate, &mut comparisons);
        let mut best = (f64::INFINITY, sequential);
        if let Some(stats) = &table.stats {
            best.0 = (stats.pages + 1) as f64 + stats.rows as f64 / 32.0;
        }
        for (name, index) in &table.indexes {
            let mut prefix = Vec::new();
            let mut equalities = 0;
            let mut estimate = table.stats.as_ref().map(|stats| stats.rows);
            let mut range = None;
            for &column in &index.columns {
                if let Some((_, _, value)) = comparisons
                    .iter()
                    .find(|(slot, op, _)| *slot == column && *op == Bin::Eq)
                {
                    value.key(&mut prefix);
                    equalities += 1;
                    if let Some(stats) = &table.stats {
                        estimate = estimate
                            .map(|rows| rows.div_ceil(stats.columns[column].distinct.max(1)));
                    }
                    continue;
                }
                let mut lower = prefix.clone();
                let mut upper = successor(&prefix);
                let mut has_range = false;
                for (_, op, value) in comparisons.iter().filter(|(slot, _, _)| *slot == column) {
                    let mut bound = prefix.clone();
                    value.key(&mut bound);
                    match op {
                        Bin::Gt => {
                            if let Some(bound) = successor(&bound) {
                                lower = lower.max(bound);
                            }
                        }
                        Bin::GtEq => lower = lower.max(bound),
                        Bin::Lt | Bin::LtEq => {
                            let bound = if *op == Bin::Lt {
                                Some(bound)
                            } else {
                                successor(&bound)
                            };
                            if let Some(bound) = bound {
                                upper = Some(upper.map_or_else(
                                    || bound.clone(),
                                    |other| other.min(bound.clone()),
                                ));
                            }
                        }
                        _ => continue,
                    }
                    has_range = true;
                }
                if has_range {
                    range = Some((lower, upper));
                    estimate = estimate.map(|rows| rows.div_ceil(3));
                }
                break;
            }
            if equalities == 0 && range.is_none() {
                continue;
            }
            if index.unique && equalities == index.columns.len() {
                estimate = Some(1);
            }
            let cost = estimate.map_or(20.0 / (equalities + 1) as f64, |rows| {
                2.0 + rows as f64 * 1.5
            });
            if cost < best.0 || (table.stats.is_none() && (cost == best.0 && index.unique)) {
                let (lower, upper) = range.unwrap_or_else(|| {
                    let upper = successor(&prefix);
                    (prefix, upper)
                });
                best = (
                    cost,
                    Self::Index {
                        name: name.clone(),
                        root: index.root,
                        lower,
                        upper,
                        estimate,
                    },
                );
            }
        }
        best.1
    }

    fn describe(&self, table: &str) -> String {
        let render = |estimate: &Option<usize>| {
            estimate.map_or_else(|| "unknown".into(), |rows| rows.to_string())
        };
        match self {
            Self::Seq { estimate } => format!(
                "Sequential Scan on {table} (estimated rows {})",
                render(estimate)
            ),
            Self::Index { name, estimate, .. } => format!(
                "Index Scan using {name} on {table} (estimated rows {})",
                render(estimate)
            ),
        }
    }

    fn visit(
        &self,
        pages: &Pages,
        table: &Table,
        mut visitor: impl FnMut(heap::RowId, Row) -> Result<bool>,
    ) -> Result<()> {
        match self {
            Self::Seq { .. } => {
                for item in heap::scan(pages, table.root)? {
                    let (id, data) = item?;
                    if !visitor(id, table.decode_row(&data)?)? {
                        break;
                    }
                }
                Ok(())
            }
            Self::Index {
                root, lower, upper, ..
            } => btree::visit(pages, *root, lower, upper.as_deref(), |key| {
                let id = heap::RowId::from_key(key)?;
                visitor(id, table.decode_row(&heap::get(pages, id)?)?)
            }),
        }
    }
}

fn collect_comparisons<'a>(expr: &'a Expr, output: &mut Vec<(usize, Bin, &'a Value)>) {
    let Expr::Binary(op, left, right) = expr else {
        return;
    };
    if *op == Bin::And {
        collect_comparisons(left, output);
        collect_comparisons(right, output);
        return;
    }
    let (column, kind, value, op) = match (&**left, &**right) {
        (Expr::Col(column, kind), Expr::Const(value)) => (*column, *kind, value, op.clone()),
        (Expr::Const(value), Expr::Col(column, kind)) => (
            *column,
            *kind,
            value,
            match op {
                Bin::Lt => Bin::Gt,
                Bin::LtEq => Bin::GtEq,
                Bin::Gt => Bin::Lt,
                Bin::GtEq => Bin::LtEq,
                other => other.clone(),
            },
        ),
        _ => return,
    };
    if matches!(op, Bin::Eq | Bin::Lt | Bin::LtEq | Bin::Gt | Bin::GtEq)
        && Type::of(value).is_some_and(|value| kind.family() == value.family())
    {
        output.push((column, op, value));
    }
}

pub(crate) fn predicate(
    ast: Option<&Ast>,
    fields: &[Field],
    params: &[Value],
) -> Result<Option<Expr>> {
    ast.map(|ast| {
        let expr = Expr::bind(ast, fields, params)?;
        expr.require_boolean()?;
        Ok(expr)
    })
    .transpose()
}

fn passes(predicate: Option<&Expr>, row: &[Value]) -> Result<bool> {
    predicate.map_or(Ok(true), |expr| Ok(expr.eval(row)?.truth()? == Some(true)))
}

pub(crate) fn matching(
    pages: &Pages,
    table: &Table,
    predicate: Option<&Expr>,
    options: &Options,
) -> Result<Vec<(heap::RowId, Row)>> {
    let mut rows = Vec::new();
    let mut work = Work::default();
    Access::plan(table, predicate).visit(pages, table, |id, row| {
        work.visit(options)?;
        if passes(predicate, &row)? {
            work.keep(&row)?;
            rows.push((id, row));
        }
        Ok(true)
    })?;
    Ok(rows)
}

#[derive(Clone, Copy)]
enum Join {
    Inner,
    Left,
    Right,
    Full,
}

enum Source<'a> {
    One,
    Table {
        name: String,
        table: &'a Table,
        access: Access,
    },
    Joined {
        left: Box<Self>,
        right: Box<Self>,
        widths: (usize, usize),
        how: Join,
        on: Option<Expr>,
    },
}

impl Source<'_> {
    fn describe(&self, output: &mut Vec<String>, depth: usize) {
        let indent = "  ".repeat(depth);
        match self {
            Self::One => output.push(format!("{indent}Constant Row")),
            Self::Table { name, access, .. } => {
                output.push(format!("{indent}{}", access.describe(name)))
            }
            Self::Joined {
                left, right, how, ..
            } => {
                let kind = match how {
                    Join::Inner => "Inner",
                    Join::Left => "Left",
                    Join::Right => "Right",
                    Join::Full => "Full",
                };
                output.push(format!("{indent}Nested Loop {kind} Join"));
                left.describe(output, depth + 1);
                right.describe(output, depth + 1);
            }
        }
    }

    fn collect(&self, pages: &Pages, options: &Options, work: &mut Work) -> Result<Vec<Row>> {
        match self {
            Self::One => Ok(vec![vec![]]),
            Self::Table { table, access, .. } => {
                let mut rows = Vec::new();
                access.visit(pages, table, |_, row| {
                    work.visit(options)?;
                    work.keep(&row)?;
                    rows.push(row);
                    Ok(true)
                })?;
                Ok(rows)
            }
            Self::Joined {
                left,
                right,
                widths,
                how,
                on,
            } => {
                let left = left.collect(pages, options, work)?;
                let right = right.collect(pages, options, work)?;
                let mut rows = Vec::new();
                let mut right_matched = vec![false; right.len()];
                for left in left {
                    let mut matched = false;
                    for (index, right) in right.iter().enumerate() {
                        work.visit(options)?;
                        let row: Row = left.iter().chain(right).cloned().collect();
                        if passes(on.as_ref(), &row)? {
                            matched = true;
                            right_matched[index] = true;
                            work.keep(&row)?;
                            rows.push(row);
                        }
                    }
                    if !matched && matches!(how, Join::Left | Join::Full) {
                        let mut row = left;
                        row.resize(widths.0 + widths.1, Value::Null);
                        work.keep(&row)?;
                        rows.push(row);
                    }
                }
                if matches!(how, Join::Right | Join::Full) {
                    for (matched, right) in right_matched.into_iter().zip(right) {
                        if !matched {
                            let mut row = vec![Value::Null; widths.0];
                            row.extend(right);
                            work.keep(&row)?;
                            rows.push(row);
                        }
                    }
                }
                Ok(rows)
            }
        }
    }
}

fn table_source<'a>(
    catalog: &'a Catalog,
    factor: &TableFactor,
) -> Result<(Source<'a>, Vec<Field>)> {
    let TableFactor::Table {
        name: object,
        alias,
        args: None,
        with_hints,
        version: None,
        partitions,
    } = factor
    else {
        return Err(unsupported("table source"));
    };
    if !with_hints.is_empty()
        || !partitions.is_empty()
        || alias
            .as_ref()
            .is_some_and(|alias| !alias.columns.is_empty())
    {
        return Err(unsupported("table hints, partitions or column aliases"));
    }
    let name = name(object)?;
    let qualifier = alias
        .as_ref()
        .map(|alias| ident(&alias.name))
        .transpose()?
        .unwrap_or_else(|| name.clone());
    let table = catalog.table(&name)?;
    Ok((
        Source::Table {
            name,
            table,
            access: Access::plan(table, None),
        },
        table.fields(&qualifier),
    ))
}

pub(crate) fn single_table(factor: &TableFactor) -> Result<String> {
    match factor {
        TableFactor::Table {
            name: object,
            alias: None,
            args: None,
            with_hints,
            version: None,
            partitions,
        } if with_hints.is_empty() && partitions.is_empty() => name(object),
        _ => Err(unsupported("mutation table source")),
    }
}

fn combined<'a>(
    left: Source<'a>,
    mut fields: Vec<Field>,
    right: Source<'a>,
    rhs: Vec<Field>,
    how: Join,
    ast: Option<&Ast>,
    params: &[Value],
) -> Result<(Source<'a>, Vec<Field>)> {
    if fields
        .iter()
        .any(|field| rhs.iter().any(|right| right.qualifier == field.qualifier))
    {
        return Err(Error::Sql("repeated table qualifier".into()));
    }
    let widths = (fields.len(), rhs.len());
    fields.extend(rhs);
    if fields.len() > 256 {
        return Err(Error::Limit("joined columns"));
    }
    let on = predicate(ast, &fields, params)?;
    Ok((
        Source::Joined {
            left: Box::new(left),
            right: Box::new(right),
            widths,
            how,
            on,
        },
        fields,
    ))
}

fn source<'a>(
    catalog: &'a Catalog,
    select: &Select,
    params: &[Value],
) -> Result<(Source<'a>, Vec<Field>)> {
    let mut input = None;
    for item in &select.from {
        let (mut tree, mut fields) = table_source(catalog, &item.relation)?;
        for join in &item.joins {
            let (other, rhs) = table_source(catalog, &join.relation)?;
            let (how, on) = match &join.join_operator {
                JoinOperator::CrossJoin => (Join::Inner, None),
                JoinOperator::Inner(JoinConstraint::On(expr)) => (Join::Inner, Some(expr)),
                JoinOperator::LeftOuter(JoinConstraint::On(expr)) => (Join::Left, Some(expr)),
                JoinOperator::RightOuter(JoinConstraint::On(expr)) => (Join::Right, Some(expr)),
                JoinOperator::FullOuter(JoinConstraint::On(expr)) => (Join::Full, Some(expr)),
                _ => return Err(unsupported("join condition or join method")),
            };
            (tree, fields) = combined(tree, fields, other, rhs, how, on, params)?;
        }
        input = Some(match input {
            Some((left, previous)) => {
                combined(left, previous, tree, fields, Join::Inner, None, params)?
            }
            None => (tree, fields),
        });
    }
    Ok(input.unwrap_or((Source::One, Vec::new())))
}

#[derive(Clone, Copy, PartialEq)]
enum Agg {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

struct Aggregate {
    kind: Agg,
    input: Option<Expr>,
}

impl Aggregate {
    fn bind(ast: &Ast, fields: &[Field], params: &[Value]) -> Result<Option<Self>> {
        let Ast::Function(function) = ast else {
            return Ok(None);
        };
        let name = name(&function.name)?;
        let kind = match name.as_str() {
            "count" => Agg::Count,
            "sum" => Agg::Sum,
            "avg" => Agg::Avg,
            "min" => Agg::Min,
            "max" => Agg::Max,
            _ => return Err(unsupported(format!("function {name}"))),
        };
        if function.filter.is_some()
            || function.null_treatment.is_some()
            || function.over.is_some()
            || !function.within_group.is_empty()
        {
            return Err(unsupported("aggregate modifiers"));
        }
        let ast::FunctionArguments::List(args) = &function.args else {
            return Err(unsupported("aggregate arguments"));
        };
        if args.duplicate_treatment.is_some() || !args.clauses.is_empty() {
            return Err(unsupported("aggregate argument modifiers"));
        }
        let input = match args.args.as_slice() {
            [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard)] if kind == Agg::Count => {
                None
            }
            [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr))] => {
                Some(Expr::bind(expr, fields, params)?)
            }
            _ => return Err(unsupported("aggregate argument list")),
        };
        if matches!(kind, Agg::Sum | Agg::Avg)
            && input
                .as_ref()
                .and_then(Expr::kind)
                .is_some_and(|kind| ![Type::BigInt, Type::Double].contains(&kind.family()))
        {
            return Err(Error::Invalid(
                "SUM and AVG require a numeric argument".into(),
            ));
        }
        Ok(Some(Self { kind, input }))
    }

    fn kind(&self) -> Option<Type> {
        match self.kind {
            Agg::Count => Some(Type::BigInt),
            Agg::Avg => Some(Type::Double),
            _ => self.input.as_ref().and_then(Expr::kind).map(Type::family),
        }
    }

    fn step(&self, state: &mut AggregateState, row: &[Value]) -> Result<()> {
        let value = self
            .input
            .as_ref()
            .map_or(Ok(Value::Boolean(true)), |expr| expr.eval(row))?;
        if value == Value::Null {
            return Ok(());
        }
        state.count += 1;
        match self.kind {
            Agg::Count => {}
            Agg::Min | Agg::Max => {
                if state.value == Value::Null
                    || (self.kind == Agg::Min && value < state.value)
                    || (self.kind == Agg::Max && value > state.value)
                {
                    state.value = value;
                }
            }
            Agg::Avg => match value {
                Value::Integer(value) => state.total += value as f64,
                Value::Real(value) => state.total += value,
                _ => return Err(corrupt("invalid AVG argument")),
            },
            Agg::Sum => {
                state.value = match (std::mem::replace(&mut state.value, Value::Null), value) {
                    (Value::Null, value) => value,
                    (Value::Integer(a), Value::Integer(b)) => Value::Integer(
                        a.checked_add(b)
                            .ok_or_else(|| Error::Invalid("SUM overflow".into()))?,
                    ),
                    (Value::Real(a), Value::Real(b)) => Value::real(a + b)?,
                    _ => {
                        return Err(Error::Invalid(
                            "SUM requires consistent numeric types".into(),
                        ));
                    }
                };
            }
        }
        Ok(())
    }

    fn finish(&self, state: &AggregateState) -> Result<Value> {
        match self.kind {
            Agg::Count => Ok(Value::Integer(state.count)),
            Agg::Avg if state.count != 0 => Value::real(state.total / state.count as f64),
            _ => Ok(state.value.clone()),
        }
    }
}

#[derive(Clone)]
struct AggregateState {
    count: i64,
    total: f64,
    value: Value,
}

enum Projection {
    Scalar(Expr),
    Group(usize),
    Aggregate(usize),
}

struct Output {
    name: String,
    kind: Option<Type>,
    project: Projection,
}

struct SelectPlan<'a> {
    source: Source<'a>,
    filter: Option<Expr>,
    groups: Vec<Expr>,
    aggs: Vec<Aggregate>,
    outputs: Vec<Output>,
    distinct: bool,
}

impl<'a> SelectPlan<'a> {
    fn bind(catalog: &'a Catalog, select: &Select, params: &[Value]) -> Result<Self> {
        let Select {
            distinct,
            top: None,
            projection,
            into: None,
            from: _,
            lateral_views,
            selection,
            group_by,
            cluster_by,
            distribute_by,
            sort_by,
            having: None,
            named_window,
            qualify: None,
            window_before_qualify: _,
            value_table_mode: None,
            connect_by: None,
        } = select
        else {
            return Err(unsupported(
                "SELECT modifier including HAVING, INTO, TOP or window clauses",
            ));
        };
        if !lateral_views.is_empty()
            || !cluster_by.is_empty()
            || !distribute_by.is_empty()
            || !sort_by.is_empty()
            || !named_window.is_empty()
            || matches!(distinct, Some(ast::Distinct::On(_)))
        {
            return Err(unsupported("SELECT modifier"));
        }
        let GroupByExpr::Expressions(group_asts) = group_by else {
            return Err(unsupported("GROUP BY ALL"));
        };
        let (mut source, scope) = source(catalog, select, params)?;
        let filter = predicate(selection.as_ref(), &scope, params)?;
        if let Source::Table { table, access, .. } = &mut source {
            *access = Access::plan(table, filter.as_ref());
        }
        let groups = group_asts
            .iter()
            .map(|expr| Expr::bind(expr, &scope, params))
            .collect::<Result<Vec<_>>>()?;
        let mut aggs = Vec::new();
        let mut outputs = Vec::new();
        let aggregate = !groups.is_empty()
            || projection.iter().any(|item| {
                matches!(
                    item,
                    SelectItem::UnnamedExpr(Ast::Function(_))
                        | SelectItem::ExprWithAlias {
                            expr: Ast::Function(_),
                            ..
                        }
                )
            });
        for item in projection {
            let (ast, alias) = match item {
                SelectItem::UnnamedExpr(ast) => (ast, None),
                SelectItem::ExprWithAlias { expr, alias } => (expr, Some(ident(alias)?)),
                SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options)
                    if options == &Default::default() && !aggregate =>
                {
                    let qualifier = if let SelectItem::QualifiedWildcard(object, _) = item {
                        Some(name(object)?)
                    } else {
                        None
                    };
                    let start = outputs.len();
                    for (slot, field) in scope.iter().enumerate().filter(|(_, field)| {
                        qualifier
                            .as_ref()
                            .is_none_or(|name| field.qualifier == *name)
                    }) {
                        outputs.push(Output {
                            name: field.name.clone(),
                            kind: Some(field.kind),
                            project: Projection::Scalar(Expr::Col(slot, field.kind)),
                        });
                    }
                    if outputs.len() == start {
                        return Err(Error::Sql("wildcard has no matching columns".into()));
                    }
                    continue;
                }
                _ => return Err(unsupported("qualified or grouped wildcard modifier")),
            };
            let name = match alias {
                Some(alias) => alias,
                None => match ast {
                    Ast::Identifier(id) => ident(id)?,
                    Ast::CompoundIdentifier(ids) => {
                        ident(ids.last().ok_or_else(|| corrupt("column name"))?)?
                    }
                    _ => ast.to_string(),
                },
            };
            let (kind, project) = if let Some(agg) = Aggregate::bind(ast, &scope, params)? {
                let kind = agg.kind();
                let position = aggs.len();
                aggs.push(agg);
                (kind, Projection::Aggregate(position))
            } else if let Some(index) = group_asts.iter().position(|group| group == ast) {
                (groups[index].kind(), Projection::Group(index))
            } else if aggregate {
                return Err(Error::Sql(format!(
                    "expression must appear in GROUP BY: {ast}"
                )));
            } else {
                let expr = Expr::bind(ast, &scope, params)?;
                (expr.kind(), Projection::Scalar(expr))
            };
            outputs.push(Output {
                name,
                kind,
                project,
            });
        }
        if outputs.len() > 128 {
            return Err(Error::Limit("projected columns"));
        }
        Ok(Self {
            source,
            filter,
            groups,
            aggs,
            outputs,
            distinct: distinct.is_some(),
        })
    }

    fn describe(&self) -> Vec<String> {
        let mut lines = vec!["Projection".into()];
        if self.distinct {
            lines.push("  Distinct".into());
        }
        if !self.aggs.is_empty() || !self.groups.is_empty() {
            lines.push("  Sorted-key Aggregation".into());
        }
        if self.filter.is_some() {
            lines.push("  Filter".into());
        }
        self.source.describe(&mut lines, 1);
        lines
    }

    fn run(
        &self,
        pages: &Pages,
        options: &Options,
        work: &mut Work,
        stop: Option<usize>,
    ) -> Result<Vec<Row>> {
        if stop == Some(0) {
            return Ok(Vec::new());
        }
        let initial = vec![
            AggregateState {
                count: 0,
                total: 0.0,
                value: Value::Null
            };
            self.aggs.len()
        ];
        let grouped = !self.aggs.is_empty() || !self.groups.is_empty();
        let mut groups = BTreeMap::new();
        if grouped && self.groups.is_empty() {
            groups.insert(vec![], initial.clone());
        }
        let mut rows = Vec::new();
        let mut accept = |row: Row, work: &mut Work| -> Result<bool> {
            if !passes(self.filter.as_ref(), &row)? {
                return Ok(true);
            }
            if grouped {
                let key = self
                    .groups
                    .iter()
                    .map(|expr| expr.eval(&row))
                    .collect::<Result<Row>>()?;
                work.keep(&key)?;
                for (agg, state) in self
                    .aggs
                    .iter()
                    .zip(groups.entry(key).or_insert_with(|| initial.clone()))
                {
                    agg.step(state, &row)?;
                }
            } else {
                let row = self
                    .outputs
                    .iter()
                    .map(|output| match &output.project {
                        Projection::Scalar(expr) => expr.eval(&row),
                        _ => Err(corrupt("invalid scalar projection")),
                    })
                    .collect::<Result<Row>>()?;
                work.keep(&row)?;
                rows.push(row);
            }
            Ok(stop.is_none_or(|limit| rows.len() < limit))
        };
        if let Source::Table { table, access, .. } = &self.source {
            access.visit(pages, table, |_, row| {
                work.visit(options)?;
                accept(row, work)
            })?;
        } else {
            for row in self.source.collect(pages, options, work)? {
                if !accept(row, work)? {
                    break;
                }
            }
        }
        for (key, states) in groups {
            let row = self
                .outputs
                .iter()
                .map(|output| match output.project {
                    Projection::Group(slot) => Ok(key[slot].clone()),
                    Projection::Aggregate(slot) => self.aggs[slot].finish(&states[slot]),
                    Projection::Scalar(_) => Err(corrupt("invalid aggregate projection")),
                })
                .collect::<Result<Row>>()?;
            work.keep(&row)?;
            rows.push(row);
        }
        if self.distinct {
            distinct(&mut rows);
        }
        Ok(rows)
    }
}

fn distinct(rows: &mut Vec<Row>) {
    let mut seen = BTreeSet::new();
    rows.retain(|row| seen.insert(row.clone()));
}

pub(crate) struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
    pub plan: Vec<String>,
}

pub(crate) fn execute(
    pages: &Pages,
    catalog: &Catalog,
    query: &Query,
    params: &[Value],
    options: &Options,
    run: bool,
) -> Result<QueryResult> {
    execute_with_work(
        pages,
        catalog,
        query,
        params,
        options,
        run,
        &mut Work::default(),
    )
}

fn execute_with_work(
    pages: &Pages,
    catalog: &Catalog,
    query: &Query,
    params: &[Value],
    options: &Options,
    run: bool,
    work: &mut Work,
) -> Result<QueryResult> {
    if query.with.is_some()
        || !query.limit_by.is_empty()
        || query.fetch.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
    {
        return Err(unsupported("WITH, FETCH, locking or LIMIT BY clause"));
    }
    let limit = count(query.limit.as_ref(), params)?;
    let offset = count(query.offset.as_ref().map(|off| &off.value), params)?.unwrap_or(0);
    let context = Context {
        pages,
        catalog,
        params,
        options,
        run,
    };
    let streaming_limit = if query.order_by.is_empty() {
        limit.map(|limit| offset.saturating_add(limit))
    } else {
        None
    };
    let (columns, _, mut rows, mut plan) = context.set(&query.body, work, streaming_limit)?;
    let ordering = query
        .order_by
        .iter()
        .map(|order| {
            let index = match &order.expr {
                Ast::Value(ast::Value::Number(number, false)) => number
                    .parse::<usize>()
                    .ok()
                    .and_then(|value| value.checked_sub(1))
                    .filter(|&value| value < columns.len())
                    .ok_or_else(|| Error::Sql("ORDER BY position out of range".into()))?,
                Ast::Identifier(id) => order_column(&columns, &ident(id)?)?,
                expr => order_column(&columns, &expr.to_string())?,
            };
            Ok((
                index,
                order.asc.unwrap_or(true),
                order.nulls_first.unwrap_or(order.asc == Some(false)),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    if !ordering.is_empty() {
        plan.insert(0, "Sort".into());
        rows.sort_by(|a, b| order_rows(a, b, &ordering));
    }
    if limit.is_some() || offset != 0 {
        plan.insert(
            0,
            format!(
                "Limit {} Offset {offset}",
                limit.map_or_else(|| "ALL".into(), |limit| limit.to_string())
            ),
        );
    }
    let rows = rows
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    Ok(QueryResult {
        columns,
        rows,
        plan,
    })
}

fn order_column(columns: &[String], name: &str) -> Result<usize> {
    let mut matches = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| *column == name);
    let (slot, _) = matches
        .next()
        .ok_or_else(|| unsupported(format!("ORDER BY requires an output column: {name}")))?;
    if matches.next().is_some() {
        return Err(Error::Sql(format!("ambiguous ORDER BY {name}")));
    }
    Ok(slot)
}

fn order_rows(left: &Row, right: &Row, ordering: &[(usize, bool, bool)]) -> Ordering {
    for &(col, ascending, nulls_first) in ordering {
        let result = match (&left[col], &right[col]) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => {
                if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Value::Null) => {
                if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (lhs, rhs) => {
                let order = lhs.cmp(rhs);
                if ascending { order } else { order.reverse() }
            }
        };
        if result != Ordering::Equal {
            return result;
        }
    }
    Ordering::Equal
}

fn count(ast: Option<&Ast>, params: &[Value]) -> Result<Option<usize>> {
    ast.map(|ast| match Expr::bind(ast, &[], params)?.eval(&[])? {
        Value::Integer(value) => usize::try_from(value)
            .map_err(|_| Error::Invalid("negative or out-of-range LIMIT/OFFSET".into())),
        _ => Err(Error::Invalid("LIMIT/OFFSET must be an integer".into())),
    })
    .transpose()
}

type SetResult = (Vec<String>, Vec<Option<Type>>, Vec<Row>, Vec<String>);

struct Context<'a> {
    pages: &'a Pages,
    catalog: &'a Catalog,
    params: &'a [Value],
    options: &'a Options,
    run: bool,
}

impl Context<'_> {
    fn set(&self, set: &SetExpr, work: &mut Work, limit: Option<usize>) -> Result<SetResult> {
        match set {
            SetExpr::Select(select) => {
                let plan = SelectPlan::bind(self.catalog, select, self.params)?;
                let limit = limit
                    .filter(|_| !plan.distinct && plan.groups.is_empty() && plan.aggs.is_empty());
                let rows = if self.run {
                    plan.run(self.pages, self.options, work, limit)?
                } else {
                    Vec::new()
                };
                Ok((
                    plan.outputs
                        .iter()
                        .map(|output| output.name.clone())
                        .collect(),
                    plan.outputs.iter().map(|output| output.kind).collect(),
                    rows,
                    plan.describe(),
                ))
            }
            SetExpr::SetOperation {
                op: ast::SetOperator::Union,
                set_quantifier,
                left,
                right,
            } => {
                let all = *set_quantifier == ast::SetQuantifier::All;
                if !all
                    && !matches!(
                        set_quantifier,
                        ast::SetQuantifier::None | ast::SetQuantifier::Distinct
                    )
                {
                    return Err(unsupported("UNION modifier"));
                }
                let (cols, mut types, mut rows, mut plan) = self.set(left, work, None)?;
                let (_, right_types, right_rows, right_plan) = self.set(right, work, None)?;
                if types.len() != right_types.len() {
                    return Err(Error::Sql("UNION column count differs".into()));
                }
                for (left, right) in types.iter_mut().zip(right_types) {
                    if let (Some(a), Some(b)) = (*left, right)
                        && a.family() != b.family()
                    {
                        return Err(unsupported("UNION between different data types"));
                    }
                    *left = left.or(right);
                }
                rows.extend(right_rows);
                if !all {
                    distinct(&mut rows);
                }
                plan.extend(right_plan);
                plan.insert(
                    0,
                    if all {
                        "Union All".into()
                    } else {
                        "Union Distinct".into()
                    },
                );
                Ok((cols, types, rows, plan))
            }
            _ => Err(unsupported("query body")),
        }
    }
}
