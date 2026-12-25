use crate::catalog::{Catalog, ColumnStats, Index, Row, Statistics, Table};
use crate::error::{Error, Result, corrupt};
use crate::expr::{Expr, ident, name, unsupported};
use crate::query::{self, Work};
use crate::storage::{Dirty, Pages};
use crate::{Database, Options, Value, btree, heap};
use serde::{Deserialize, Serialize};
use sqlparser::ast::{self, Expr as Ast, ObjectType, SetExpr, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use std::collections::BTreeSet;
use std::time::Instant;

const MAX_SQL: usize = 128 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub command: String,
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
    pub affected: usize,
}

impl Response {
    fn command(command: &str, affected: usize) -> Self {
        Self {
            command: command.into(),
            columns: Vec::new(),
            rows: Vec::new(),
            affected,
        }
    }

    fn rows(
        command: &str,
        columns: impl IntoIterator<Item = impl Into<String>>,
        rows: Vec<Row>,
    ) -> Self {
        Self {
            command: command.into(),
            columns: columns.into_iter().map(Into::into).collect(),
            affected: rows.len(),
            rows,
        }
    }
}

pub struct Session {
    database: Database,
    transaction: Option<Pages>,
    savepoints: Vec<(String, Dirty)>,
}

#[derive(Clone)]
pub struct Prepared {
    statement: Statement,
}

impl Prepared {
    pub fn parse(sql: &str) -> Result<Self> {
        if sql.len() > MAX_SQL {
            return Err(Error::Limit("SQL text bytes"));
        }
        let mut statements = Parser::parse_sql(&PostgreSqlDialect {}, sql)
            .or_else(|error| {
                let input = sql.trim_start();
                let Some((command, table)) = input.split_once(char::is_whitespace) else {
                    return Err(error);
                };
                let prefix = match command.to_ascii_lowercase().as_str() {
                    "describe" | "desc" => "EXPLAIN TABLE",
                    "analyze" | "analyse" => "ANALYZE TABLE",
                    _ => return Err(error),
                };
                Parser::parse_sql(
                    &PostgreSqlDialect {},
                    &format!("{prefix} {}", table.trim_start()),
                )
            })
            .map_err(|error| Error::Sql(error.to_string()))?;
        if statements.len() != 1 {
            return Err(Error::Sql("expected exactly one SQL statement".into()));
        }
        Ok(Self {
            statement: statements.pop().unwrap(),
        })
    }

    pub fn is_read_only(&self) -> bool {
        match &self.statement {
            Statement::Query(_)
            | Statement::ShowTables { .. }
            | Statement::ShowVariable { .. }
            | Statement::ExplainTable { .. }
            | Statement::StartTransaction { .. }
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint { .. }
            | Statement::ReleaseSavepoint { .. } => true,
            Statement::Explain { statement, .. } => {
                matches!(statement.as_ref(), Statement::Query(_))
            }
            _ => false,
        }
    }
}

impl Database {
    pub fn session(&self) -> Session {
        Session {
            database: self.clone(),
            transaction: None,
            savepoints: Vec::new(),
        }
    }

    pub fn validate_indexes(&self) -> Result<Vec<IndexReport>> {
        let pages = self.begin_pages()?;
        let catalog = Catalog::read(&pages)?;
        let mut reports = Vec::new();
        for (name, table) in catalog.tables {
            for (index_name, index) in &table.indexes {
                let keys = btree::validate(&pages, index.root)?;
                let mut expected = Vec::new();
                let mut work = Work::default();
                for record in heap::scan(&pages, table.root)? {
                    work.visit(self.options())?;
                    let (id, data) = record?;
                    let row = table.decode_row(&data)?;
                    work.keep(&row)?;
                    expected.push(index.key(&row, id));
                }
                expected.sort_unstable();
                if expected.len() != keys {
                    return Err(corrupt(format!(
                        "index {index_name} key count differs from heap"
                    )));
                }
                let mut expected = expected.iter();
                btree::visit(&pages, index.root, &[], None, |actual| {
                    if expected.next().is_none_or(|key| key.as_slice() != actual) {
                        return Err(corrupt(format!("index {index_name} key differs from heap")));
                    }
                    Ok(true)
                })?;
                reports.push(IndexReport {
                    index: index_name.clone(),
                    table: name.clone(),
                    keys,
                });
            }
        }
        pages.commit()?;
        Ok(reports)
    }
}

#[derive(Debug, Serialize)]
pub struct IndexReport {
    pub index: String,
    pub table: String,
    pub keys: usize,
}

impl Session {
    pub fn in_transaction(&self) -> bool {
        self.transaction.is_some()
    }

    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<Response> {
        if sql
            .trim()
            .trim_end_matches(';')
            .trim_end()
            .eq_ignore_ascii_case("checkpoint")
        {
            if self.in_transaction() || !params.is_empty() {
                return Err(Error::Sql(
                    "CHECKPOINT requires an autocommit session and no parameters".into(),
                ));
            }
            self.database.checkpoint()?;
            return Ok(Response::command("CHECKPOINT", 0));
        }
        self.execute_prepared(&Prepared::parse(sql)?, params)
    }

    pub fn execute_prepared(&mut self, prepared: &Prepared, params: &[Value]) -> Result<Response> {
        if params.len() > 1024
            || params
                .iter()
                .map(|param| match param {
                    Value::Text(value) => value.len(),
                    Value::Blob(value) => value.len(),
                    _ => 8,
                })
                .sum::<usize>()
                > 1024 * 1024
        {
            return Err(Error::Limit("parameters in one statement"));
        }
        match &prepared.statement {
            Statement::StartTransaction {
                modes,
                modifier: None,
                ..
            } if modes.is_empty() => {
                if self.in_transaction() {
                    return Err(Error::Sql("transaction already active".into()));
                }
                self.transaction = Some(self.database.begin_pages()?);
                Ok(Response::command("BEGIN", 0))
            }
            Statement::Commit { chain: false } => {
                let transaction = self.transaction.take().ok_or_else(no_transaction)?;
                self.savepoints.clear();
                transaction.commit()?;
                Ok(Response::command("COMMIT", 0))
            }
            Statement::Rollback {
                chain: false,
                savepoint,
            } => {
                if let Some(savepoint) = savepoint {
                    let index = self.savepoint(savepoint)?;
                    let transaction = self.transaction.as_mut().ok_or_else(no_transaction)?;
                    transaction.dirty = self.savepoints[index].1.clone();
                    self.savepoints.truncate(index + 1);
                } else {
                    self.transaction.take().ok_or_else(no_transaction)?;
                    self.savepoints.clear();
                }
                Ok(Response::command("ROLLBACK", 0))
            }
            Statement::Savepoint { name } => {
                let transaction = self.transaction.as_ref().ok_or_else(no_transaction)?;
                if self.savepoints.len() >= 8 {
                    return Err(Error::Limit("savepoints"));
                }
                self.savepoints
                    .push((ident(name)?, transaction.dirty.clone()));
                Ok(Response::command("SAVEPOINT", 0))
            }
            Statement::ReleaseSavepoint { name } => {
                let index = self.savepoint(name)?;
                self.savepoints.truncate(index);
                Ok(Response::command("RELEASE", 0))
            }
            statement => {
                let options = self.database.options();
                if let Some(transaction) = &mut self.transaction {
                    let before = transaction.dirty.clone();
                    let result = execute(statement, transaction, options, params);
                    if result.is_err() {
                        transaction.dirty = before;
                    }
                    return result;
                }
                let mut pages = self.database.begin_pages()?;
                let result = execute(statement, &mut pages, options, params)?;
                pages.commit()?;
                Ok(result)
            }
        }
    }

    fn savepoint(&self, id: &ast::Ident) -> Result<usize> {
        if !self.in_transaction() {
            return Err(no_transaction());
        }
        let name = ident(id)?;
        self.savepoints
            .iter()
            .rposition(|(saved, _)| *saved == name)
            .ok_or_else(|| Error::NotFound(format!("savepoint {name}")))
    }
}

fn no_transaction() -> Error {
    Error::Sql("no active transaction".into())
}

fn execute(
    statement: &Statement,
    pages: &mut Pages,
    options: &Options,
    params: &[Value],
) -> Result<Response> {
    let mut catalog = Catalog::read(pages)?;
    let response = match statement {
        Statement::Query(query) => {
            let output = query::execute(pages, &catalog, query, params, options, true)?;
            Response::rows("SELECT", output.columns, output.rows)
        }
        Statement::Explain {
            analyze,
            verbose: false,
            statement,
            format: None,
            ..
        } => {
            let Statement::Query(query) = statement.as_ref() else {
                return Err(unsupported("EXPLAIN for non-query statements"));
            };
            let start = Instant::now();
            let before = pages.read_stats();
            let mut output = query::execute(pages, &catalog, query, params, options, *analyze)?;
            if *analyze {
                let after = pages.read_stats();
                output.plan.push(format!("Actual rows {}  Execution {:.3} ms  Disk reads {}  Buffer hits {}  Buffer misses {}",
                    output.rows.len(), start.elapsed().as_secs_f64() * 1000.0, after[0] - before[0], after[1] - before[1], after[2] - before[2]));
            }
            Response::rows(
                "EXPLAIN",
                ["plan"],
                output
                    .plan
                    .into_iter()
                    .map(|line| vec![Value::Text(line)])
                    .collect(),
            )
        }
        Statement::ShowTables {
            extended: false,
            full: false,
            db_name: None,
            filter: None,
        } => show_tables(&catalog),
        Statement::ShowVariable { variable }
            if variable.len() == 1 && ident(&variable[0])? == "tables" =>
        {
            show_tables(&catalog)
        }
        Statement::ExplainTable {
            hive_format: None,
            table_name,
            ..
        } => {
            let table = catalog.table(&name(table_name)?)?;
            Response::rows(
                "DESCRIBE",
                ["column", "type", "nullable", "default"],
                table
                    .columns
                    .iter()
                    .map(|column| {
                        vec![
                            Value::Text(column.name.clone()),
                            Value::Text(column.kind.label()),
                            Value::Boolean(column.nullable),
                            column.default.clone(),
                        ]
                    })
                    .collect(),
            )
        }
        Statement::CreateTable {
            name: object,
            if_not_exists,
            columns,
            constraints,
            or_replace: false,
            temporary: false,
            external: false,
            global: None,
            transient: false,
            hive_distribution: ast::HiveDistributionStyle::NONE,
            hive_formats,
            table_properties,
            with_options,
            file_format: None,
            location: None,
            query: None,
            without_rowid: false,
            like: None,
            clone: None,
            engine: None,
            comment: None,
            auto_increment_offset: None,
            default_charset: None,
            collation: None,
            on_commit: None,
            on_cluster: None,
            order_by: None,
            partition_by: None,
            cluster_by: None,
            options: None,
            strict: false,
        } if table_properties.is_empty()
            && with_options.is_empty()
            && hive_formats
                .as_ref()
                .is_none_or(|formats| *formats == Default::default()) =>
        {
            let name = name(object)?;
            if catalog.tables.contains_key(&name) {
                if *if_not_exists {
                    return Ok(Response::command("CREATE TABLE", 0));
                }
                return Err(Error::Exists(format!("table {name}")));
            }
            let table = Table::create(pages, &name, columns, constraints)?;
            for index in table.indexes.keys() {
                if catalog.index_owner(index).is_some() {
                    return Err(Error::Exists(format!("index {index}")));
                }
            }
            catalog.tables.insert(name, table);
            catalog.write(pages)?;
            Response::command("CREATE TABLE", 0)
        }
        Statement::CreateIndex {
            name: Some(object),
            table_name,
            using,
            columns,
            unique,
            concurrently: false,
            if_not_exists,
            include,
            nulls_distinct: None,
            predicate: None,
        } if include.is_empty()
            && using
                .as_ref()
                .is_none_or(|using| using.value.eq_ignore_ascii_case("btree")) =>
        {
            let table_name = name(table_name)?;
            let index_name = name(object)?;
            if catalog.index_owner(&index_name).is_some() {
                if *if_not_exists {
                    return Ok(Response::command("CREATE INDEX", 0));
                }
                return Err(Error::Exists(format!("index {index_name}")));
            }
            let table = catalog.table(&table_name)?;
            let columns = columns
                .iter()
                .map(|column| match column {
                    ast::OrderByExpr {
                        expr: Ast::Identifier(id),
                        asc: None | Some(true),
                        nulls_first: None,
                    } => Ok(id.clone()),
                    _ => Err(unsupported("index expression or ordering")),
                })
                .collect::<Result<Vec<_>>>()?;
            let positions = table.indices(&columns)?;
            let rows = query::matching(pages, table, None, options)?;
            let index = Index {
                root: btree::create(pages)?,
                columns: positions,
                unique: *unique,
                constraint: false,
            };
            for (id, row) in rows {
                index.insert(pages, &row, id)?;
            }
            catalog
                .tables
                .get_mut(&table_name)
                .unwrap()
                .indexes
                .insert(index_name, index);
            catalog.write(pages)?;
            Response::command("CREATE INDEX", 0)
        }
        Statement::Drop {
            object_type: ObjectType::Table | ObjectType::Index,
            if_exists,
            names,
            cascade: false,
            purge: false,
            temporary: false,
            ..
        } => {
            let table_drop = matches!(
                statement,
                Statement::Drop {
                    object_type: ObjectType::Table,
                    ..
                }
            );
            for object in names {
                let name = name(object)?;
                if table_drop {
                    if let Some(table) = catalog.tables.remove(&name) {
                        heap::truncate(pages, table.root)?;
                        pages.free(table.root)?;
                        for index in table.indexes.values() {
                            btree::drop_tree(pages, index.root)?;
                        }
                    } else if !if_exists {
                        return Err(Error::NotFound(format!("table {name}")));
                    }
                } else if let Some(owner) = catalog.index_owner(&name).map(str::to_owned) {
                    let indexes = &mut catalog.tables.get_mut(&owner).unwrap().indexes;
                    let index = indexes.remove(&name).unwrap();
                    if index.constraint {
                        return Err(Error::Constraint(format!(
                            "index {name} enforces a constraint"
                        )));
                    }
                    btree::drop_tree(pages, index.root)?;
                } else if !if_exists {
                    return Err(Error::NotFound(format!("index {name}")));
                }
            }
            catalog.write(pages)?;
            Response::command(
                if table_drop {
                    "DROP TABLE"
                } else {
                    "DROP INDEX"
                },
                0,
            )
        }
        Statement::Truncate {
            table_name,
            partitions: None,
            ..
        } => {
            let name = name(table_name)?;
            let table = catalog
                .tables
                .get_mut(&name)
                .ok_or_else(|| Error::NotFound(format!("table {name}")))?;
            heap::truncate(pages, table.root)?;
            for index in table.indexes.values_mut() {
                btree::drop_tree(pages, index.root)?;
                index.root = btree::create(pages)?;
            }
            table.stats = None;
            catalog.write(pages)?;
            Response::command("TRUNCATE", 0)
        }
        Statement::Insert(insert) => insert_rows(insert, pages, &catalog, options, params)?,
        Statement::Update {
            table,
            assignments,
            from: None,
            selection,
            returning: None,
        } if table.joins.is_empty() => {
            let name = query::single_table(&table.relation)?;
            let table = catalog.table(&name)?;
            let fields = table.fields(&name);
            let filter = query::predicate(selection.as_ref(), &fields, params)?;
            let checks = table.bind_checks(&name)?;
            let mut bound = Vec::new();
            for assignment in assignments {
                let [column] = assignment.id.as_slice() else {
                    return Err(unsupported("qualified assignment target"));
                };
                let position = table.position(&ident(column)?)?;
                if bound.iter().any(|(slot, _)| *slot == position) {
                    return Err(Error::Sql("duplicate assignment target".into()));
                }
                bound.push((position, Expr::bind(&assignment.value, &fields, params)?));
            }
            let rows = query::matching(pages, table, filter.as_ref(), options)?;
            let mut updates = Vec::with_capacity(rows.len());
            let mut work = Work::default();
            for (id, row) in rows {
                let mut updated = row.clone();
                for (position, value) in &bound {
                    updated[*position] = value.eval(&row)?;
                }
                let updated = table.prepare_row(updated, &checks)?;
                work.keep(&updated)?;
                table.delete(pages, &row, id)?;
                updates.push(updated);
            }
            for row in &updates {
                table.insert(pages, row)?;
            }
            Response::command("UPDATE", updates.len())
        }
        Statement::Delete(delete) => {
            let ast::Delete {
                tables,
                from,
                using: None,
                selection,
                returning: None,
                order_by,
                limit: None,
            } = delete
            else {
                return Err(unsupported("DELETE modifier"));
            };
            let from = match from {
                ast::FromTable::WithFromKeyword(from) | ast::FromTable::WithoutKeyword(from) => {
                    from
                }
            };
            let [from] = from.as_slice() else {
                return Err(unsupported("DELETE source"));
            };
            if !tables.is_empty() || !order_by.is_empty() || !from.joins.is_empty() {
                return Err(unsupported("DELETE modifier"));
            }
            let name = query::single_table(&from.relation)?;
            let table = catalog.table(&name)?;
            let filter = query::predicate(selection.as_ref(), &table.fields(&name), params)?;
            let rows = query::matching(pages, table, filter.as_ref(), options)?;
            for (id, row) in &rows {
                table.delete(pages, row, *id)?;
            }
            Response::command("DELETE", rows.len())
        }
        Statement::Analyze {
            table_name,
            partitions: None,
            for_columns: false,
            columns,
            cache_metadata: false,
            noscan: false,
            compute_statistics: false,
        } if columns.is_empty() => {
            let name = name(table_name)?;
            let table = catalog
                .tables
                .get_mut(&name)
                .ok_or_else(|| Error::NotFound(format!("table {name}")))?;
            let mut work = Work::default();
            let mut page_ids = BTreeSet::new();
            let mut values = vec![BTreeSet::new(); table.columns.len()];
            let mut columns = vec![ColumnStats::default(); table.columns.len()];
            let mut rows = 0;
            for record in heap::scan(pages, table.root)? {
                work.visit(options)?;
                let (id, record) = record?;
                let row = table.decode_row(&record)?;
                work.keep(&row)?;
                rows += 1;
                page_ids.insert(id.page);
                for (position, value) in row.into_iter().enumerate() {
                    if value == Value::Null {
                        columns[position].nulls += 1;
                    } else {
                        values[position].insert(value);
                    }
                }
            }
            for (column, values) in columns.iter_mut().zip(values) {
                column.distinct = values.len();
                column.min = values.first().cloned();
                column.max = values.last().cloned();
            }
            table.stats = Some(Statistics {
                rows,
                pages: page_ids.len(),
                columns,
            });
            catalog.write(pages)?;
            Response::command("ANALYZE", rows)
        }
        _ => return Err(unsupported("statement or statement modifiers")),
    };
    query::limit_results(options, &response.rows)?;
    Ok(response)
}

fn show_tables(catalog: &Catalog) -> Response {
    Response::rows(
        "SHOW TABLES",
        ["table"],
        catalog
            .tables
            .keys()
            .map(|name| vec![Value::Text(name.clone())])
            .collect(),
    )
}

fn insert_rows(
    insert: &ast::Insert,
    pages: &mut Pages,
    catalog: &Catalog,
    options: &Options,
    params: &[Value],
) -> Result<Response> {
    let ast::Insert {
        or: None,
        ignore: false,
        into: _,
        table_name,
        table_alias: None,
        columns,
        overwrite: false,
        source: Some(source),
        partitioned: None,
        after_columns,
        table: false,
        on: None,
        returning: None,
        replace_into: false,
        priority: None,
        insert_alias: None,
    } = insert
    else {
        return Err(unsupported("INSERT modifier or missing source"));
    };
    if !after_columns.is_empty() {
        return Err(unsupported("INSERT partition columns"));
    }
    let name = name(table_name)?;
    let table = catalog.table(&name)?;
    let positions = if columns.is_empty() {
        (0..table.columns.len()).collect()
    } else {
        table.indices(columns)?
    };
    let checks = table.bind_checks(&name)?;
    let defaults: Row = table
        .columns
        .iter()
        .map(|col| col.default.clone())
        .collect();
    let add = |pages: &mut Pages, input: Row| -> Result<()> {
        if input.len() != positions.len() {
            return Err(Error::Sql("wrong number of INSERT values".into()));
        }
        let mut row = defaults.clone();
        for (&position, value) in positions.iter().zip(input) {
            row[position] = value;
        }
        table.insert(pages, &table.prepare_row(row, &checks)?)
    };
    let affected = if let SetExpr::Values(values) = &*source.body {
        if source.with.is_some()
            || !source.order_by.is_empty()
            || source.limit.is_some()
            || !source.limit_by.is_empty()
            || source.offset.is_some()
            || source.fetch.is_some()
            || !source.locks.is_empty()
            || source.for_clause.is_some()
        {
            return Err(unsupported("INSERT VALUES query modifier"));
        }
        for row in &values.rows {
            if row.len() != positions.len() {
                return Err(Error::Sql("wrong number of INSERT values".into()));
            }
            let input = row
                .iter()
                .zip(&positions)
                .map(|(ast, &slot)| match ast {
                    Ast::Identifier(id)
                        if id.quote_style.is_none() && id.value.eq_ignore_ascii_case("default") =>
                    {
                        Ok(defaults[slot].clone())
                    }
                    _ => Expr::bind(ast, &[], params)?.eval(&[]),
                })
                .collect::<Result<_>>()?;
            add(pages, input)?;
        }
        values.rows.len()
    } else {
        let rows = query::execute(pages, catalog, source, params, options, true)?.rows;
        let count = rows.len();
        for row in rows {
            add(pages, row)?;
        }
        count
    };
    Ok(Response::command("INSERT", affected))
}
