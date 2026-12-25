use crate::error::{Error, Result, corrupt};
use crate::expr::{Expr, Field, ident, unsupported};
use crate::storage::{CATALOG, PageId, Pages};
use crate::value::{Type, Value};
use crate::{blob, btree, heap};
use serde::{Deserialize, Serialize};
use sqlparser::ast::{CharacterLength, ColumnDef, ColumnOption, DataType, TableConstraint};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) type Row = Vec<Value>;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Catalog {
    pub tables: BTreeMap<String, Table>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Table {
    pub root: PageId,
    pub columns: Vec<Column>,
    pub indexes: BTreeMap<String, Index>,
    pub checks: Vec<String>,
    pub stats: Option<Statistics>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Column {
    pub name: String,
    pub kind: Type,
    pub nullable: bool,
    pub default: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Index {
    pub root: PageId,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub constraint: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Statistics {
    pub rows: usize,
    pub pages: usize,
    pub columns: Vec<ColumnStats>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct ColumnStats {
    pub distinct: usize,
    pub nulls: usize,
    pub min: Option<Value>,
    pub max: Option<Value>,
}

impl Catalog {
    pub fn read(pages: &Pages) -> Result<Self> {
        let bytes = blob::read(pages, CATALOG)?;
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        let (catalog, remaining): (Self, _) = postcard::take_from_bytes(&bytes)
            .map_err(|error| corrupt(format!("invalid catalog encoding: {error}")))?;
        if !remaining.is_empty() {
            return Err(corrupt("trailing catalog bytes"));
        }
        let bound = pages.high_water()?;
        for table in catalog.tables.values() {
            if table.root <= CATALOG
                || table.root >= bound
                || table.columns.is_empty()
                || table.columns.len() > 128
                || table
                    .stats
                    .as_ref()
                    .is_some_and(|stats| stats.columns.len() != table.columns.len())
            {
                return Err(corrupt("invalid table catalog entry"));
            }
            for index in table.indexes.values() {
                if index.root <= CATALOG
                    || index.root >= bound
                    || index.columns.is_empty()
                    || index
                        .columns
                        .iter()
                        .any(|&column| column >= table.columns.len())
                {
                    return Err(corrupt("invalid index catalog entry"));
                }
            }
        }
        Ok(catalog)
    }

    pub fn write(&self, pages: &mut Pages) -> Result<()> {
        let data = postcard::to_allocvec(self).map_err(|_| Error::Limit("catalog bytes"))?;
        blob::write(pages, CATALOG, &data)
    }

    pub fn table(&self, name: &str) -> Result<&Table> {
        self.tables
            .get(name)
            .ok_or_else(|| Error::NotFound(format!("table {name}")))
    }

    pub fn index_owner(&self, name: &str) -> Option<&str> {
        self.tables
            .iter()
            .find_map(|(table, value)| value.indexes.contains_key(name).then_some(table.as_str()))
    }
}

impl Table {
    pub fn create(
        pages: &mut Pages,
        name: &str,
        defs: &[ColumnDef],
        constraints: &[TableConstraint],
    ) -> Result<Self> {
        if defs.is_empty() || defs.len() > 128 {
            return Err(Error::Limit("table must have 1–128 columns"));
        }
        let mut table = Self {
            root: heap::create(pages)?,
            columns: Vec::new(),
            indexes: BTreeMap::new(),
            checks: Vec::new(),
            stats: None,
        };
        let mut keys = Vec::new();
        for def in defs {
            let column_name = ident(&def.name)?;
            if table
                .columns
                .iter()
                .any(|column| column.name == column_name)
            {
                return Err(Error::Exists(format!("column {column_name}")));
            }
            if def.collation.is_some() {
                return Err(unsupported("column collation"));
            }
            let kind = datatype(&def.data_type)?;
            let mut column = Column {
                name: column_name.clone(),
                kind,
                nullable: true,
                default: Value::Null,
            };
            let mut default_seen = false;
            for option in &def.options {
                match &option.option {
                    ColumnOption::Null => {}
                    ColumnOption::NotNull => column.nullable = false,
                    ColumnOption::Default(ast) if !default_seen => {
                        default_seen = true;
                        column.default = kind.coerce(Expr::bind(ast, &[], &[])?.eval(&[])?)?;
                    }
                    ColumnOption::Unique {
                        is_primary,
                        characteristics: None,
                    } => {
                        let index_name = option.name.as_ref().map(ident).transpose()?;
                        keys.push((index_name, vec![table.columns.len()], *is_primary));
                    }
                    ColumnOption::Check(ast) => table.checks.push(ast.to_string()),
                    option => return Err(unsupported(format!("column option {option}"))),
                }
            }
            table.columns.push(column);
        }
        for constraint in constraints {
            let (name, columns, primary) = match constraint {
                TableConstraint::PrimaryKey {
                    name,
                    index_name: None,
                    index_type: None,
                    columns,
                    index_options,
                    characteristics: None,
                } if index_options.is_empty() => (name, columns, true),
                TableConstraint::Unique {
                    name,
                    index_name: None,
                    index_type: None,
                    columns,
                    index_options,
                    characteristics: None,
                    ..
                } if index_options.is_empty() => (name, columns, false),
                TableConstraint::Check { expr, .. } => {
                    table.checks.push(expr.to_string());
                    continue;
                }
                other => return Err(unsupported(format!("table constraint {other}"))),
            };
            keys.push((
                name.as_ref().map(ident).transpose()?,
                table.indices(columns)?,
                primary,
            ));
        }
        let mut primary_seen = false;
        for (ordinal, (index_name, columns, primary)) in keys.into_iter().enumerate() {
            if primary {
                if primary_seen {
                    return Err(Error::Sql("multiple primary keys".into()));
                }
                primary_seen = true;
                for &position in &columns {
                    table.columns[position].nullable = false;
                }
            }
            let name = index_name.unwrap_or_else(|| {
                if primary {
                    format!("{name}_pkey")
                } else {
                    format!("{name}_key_{ordinal}")
                }
            });
            if table.indexes.contains_key(&name) {
                return Err(Error::Exists(format!("index {name}")));
            }
            table.indexes.insert(
                name,
                Index {
                    root: btree::create(pages)?,
                    columns,
                    unique: true,
                    constraint: true,
                },
            );
        }
        table.bind_checks(name)?;
        Ok(table)
    }

    pub fn position(&self, column: &str) -> Result<usize> {
        self.columns
            .iter()
            .position(|field| field.name == column)
            .ok_or_else(|| Error::NotFound(format!("column {column}")))
    }

    pub fn indices(&self, columns: &[sqlparser::ast::Ident]) -> Result<Vec<usize>> {
        let positions = columns
            .iter()
            .map(|id| self.position(&ident(id)?))
            .collect::<Result<Vec<_>>>()?;
        if positions.is_empty()
            || positions.iter().copied().collect::<BTreeSet<_>>().len() != positions.len()
        {
            return Err(Error::Invalid("empty or repeated column list".into()));
        }
        Ok(positions)
    }

    pub fn fields(&self, qualifier: &str) -> Vec<Field> {
        self.columns
            .iter()
            .map(|column| Field {
                qualifier: qualifier.into(),
                name: column.name.clone(),
                kind: column.kind,
            })
            .collect()
    }

    pub fn bind_checks(&self, name: &str) -> Result<Vec<Expr>> {
        let fields = self.fields(name);
        self.checks
            .iter()
            .map(|source| {
                let expr = Parser::new(&PostgreSqlDialect {})
                    .try_with_sql(source)
                    .and_then(|mut parser| parser.parse_expr())
                    .map_err(|error| Error::Sql(error.to_string()))?;
                let bound = Expr::bind(&expr, &fields, &[])?;
                bound.require_boolean()?;
                Ok(bound)
            })
            .collect()
    }

    pub fn prepare_row(&self, row: Row, checks: &[Expr]) -> Result<Row> {
        if row.len() != self.columns.len() {
            return Err(Error::Sql("wrong number of values".into()));
        }
        let row = self
            .columns
            .iter()
            .zip(row)
            .map(|(column, value)| {
                if !column.nullable && value == Value::Null {
                    return Err(Error::Constraint(format!("{} is NOT NULL", column.name)));
                }
                column.kind.coerce(value)
            })
            .collect::<Result<Row>>()?;
        for check in checks {
            if check.eval(&row)?.truth()? == Some(false) {
                return Err(Error::Constraint("CHECK predicate failed".into()));
            }
        }
        Ok(row)
    }

    pub fn decode_row(&self, data: &[u8]) -> Result<Row> {
        let row = crate::record::decode(data, self.columns.len())?;
        if row.len() != self.columns.len()
            || row.iter().zip(&self.columns).any(|(value, col)| {
                (value == &Value::Null && !col.nullable)
                    || Type::of(value).is_some_and(|typ| typ.family() != col.kind.family())
                    || matches!(value, Value::Real(real) if !real.is_finite())
            })
        {
            return Err(corrupt("heap record differs from schema"));
        }
        Ok(row)
    }

    pub fn insert(&self, pages: &mut Pages, row: &[Value]) -> Result<()> {
        let record = crate::record::encode(row, pages.capacity)?;
        let id = heap::insert(pages, self.root, record)?;
        for index in self.indexes.values() {
            index.insert(pages, row, id)?;
        }
        Ok(())
    }

    pub fn delete(&self, pages: &mut Pages, row: &[Value], id: heap::RowId) -> Result<()> {
        for index in self.indexes.values() {
            btree::delete(pages, index.root, &index.key(row, id))?;
        }
        heap::delete(pages, self.root, id)
    }
}

impl Index {
    pub fn key(&self, row: &[Value], id: heap::RowId) -> Vec<u8> {
        let mut key = Vec::new();
        for &column in &self.columns {
            row[column].key(&mut key);
        }
        key.extend_from_slice(&id.key());
        key
    }

    pub fn insert(&self, pages: &mut Pages, row: &[Value], id: heap::RowId) -> Result<()> {
        let key = self.key(row, id);
        if self.unique
            && self
                .columns
                .iter()
                .all(|&column| row[column] != Value::Null)
        {
            let prefix = &key[..key.len() - 6];
            let end = successor(prefix);
            btree::visit(pages, self.root, prefix, end.as_deref(), |_| {
                Err(Error::Constraint("duplicate unique key".into()))
            })?;
        }
        btree::insert(pages, self.root, key)
    }
}

pub(crate) fn successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let index = prefix.iter().rposition(|&b| b < 255)?;
    let mut upper = prefix[..=index].to_vec();
    upper[index] += 1;
    Some(upper)
}

fn datatype(value: &DataType) -> Result<Type> {
    Ok(match value {
        DataType::Boolean | DataType::Bool => Type::Boolean,
        DataType::SmallInt(None) | DataType::Int2(None) => Type::SmallInt,
        DataType::Integer(None) | DataType::Int(None) | DataType::Int4(None) => Type::Integer,
        DataType::BigInt(None) | DataType::Int8(None) => Type::BigInt,
        DataType::Real | DataType::Float4 => Type::Real,
        DataType::Double | DataType::DoublePrecision | DataType::Float8 => Type::Double,
        DataType::Text | DataType::Varchar(None) | DataType::CharacterVarying(None) => {
            Type::Text(None)
        }
        DataType::Varchar(Some(CharacterLength::IntegerLength { length, unit: None }))
        | DataType::CharacterVarying(Some(CharacterLength::IntegerLength { length, unit: None }))
            if *length > 0 =>
        {
            Type::Text(Some(*length))
        }
        DataType::Blob(None) | DataType::Bytea => Type::Blob,
        _ => return Err(unsupported(format!("data type {value}"))),
    })
}
