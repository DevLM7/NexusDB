use crate::error::{Error, Result};
use crate::value::{Type, Value};
use sqlparser::ast::{
    BinaryOperator as Bin, Expr as Ast, Ident, ObjectName, UnaryOperator as Un, Value as Literal,
};

pub(crate) fn unsupported(feature: impl Into<String>) -> Error {
    Error::Unsupported(feature.into())
}

pub(crate) fn ident(id: &Ident) -> Result<String> {
    if id.value.is_empty() || id.value.len() > 128 || id.value.contains('\0') {
        return Err(Error::Invalid(
            "identifier must contain 1–128 bytes without NUL".into(),
        ));
    }
    Ok(if id.quote_style.is_some() {
        id.value.clone()
    } else {
        id.value.to_ascii_lowercase()
    })
}

pub(crate) fn name(object: &ObjectName) -> Result<String> {
    match object.0.as_slice() {
        [id] => ident(id),
        _ => Err(unsupported("qualified object name")),
    }
}

#[derive(Clone)]
pub(crate) struct Field {
    pub qualifier: String,
    pub name: String,
    pub kind: Type,
}

#[derive(Clone)]
pub(crate) enum Expr {
    Const(Value),
    Col(usize, Type),
    Binary(Bin, Box<Expr>, Box<Expr>),
    Unary(Un, Box<Expr>),
    IsNull(Box<Expr>, bool),
    In(Box<Expr>, Vec<Expr>, bool),
    Like(Box<Expr>, Box<Expr>, bool),
    Case(Vec<(Expr, Expr)>, Box<Expr>),
}

impl Expr {
    pub fn bind(ast: &Ast, scope: &[Field], params: &[Value]) -> Result<Self> {
        let bind = |ast| Self::bind(ast, scope, params);
        Ok(match ast {
            Ast::Identifier(id) => column(None, id, scope)?,
            Ast::CompoundIdentifier(ids) => match ids.as_slice() {
                [qualifier, id] => column(Some(ident(qualifier)?), id, scope)?,
                _ => return Err(unsupported("qualified column reference")),
            },
            Ast::Value(value) => Self::Const(literal(value, params)?),
            Ast::Nested(value) => bind(value)?,
            Ast::BinaryOp { left, op, right } => {
                Self::binary(op.clone(), bind(left)?, bind(right)?)?
            }
            Ast::UnaryOp { op, expr } => {
                if *op == Un::Minus
                    && matches!(&**expr, Ast::Value(Literal::Number(n, _)) if n == "9223372036854775808")
                {
                    return Ok(Self::Const(Value::Integer(i64::MIN)));
                }
                let bound = bind(expr)?;
                match op {
                    Un::Not => bound.require_boolean()?,
                    Un::Plus | Un::Minus if bound.kind().is_none_or(is_numeric) => {}
                    Un::Plus | Un::Minus => {
                        return Err(Error::Invalid("numeric unary operand required".into()));
                    }
                    _ => return Err(unsupported(format!("unary operator {op}"))),
                }
                Self::Unary(*op, Box::new(bound))
            }
            Ast::IsNull(expr) | Ast::IsNotNull(expr) => {
                Self::IsNull(Box::new(bind(expr)?), matches!(ast, Ast::IsNotNull(_)))
            }
            Ast::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let value = bind(expr)?;
                let ge = Self::binary(Bin::GtEq, value.clone(), bind(low)?)?;
                let le = Self::binary(Bin::LtEq, value, bind(high)?)?;
                let both = Self::binary(Bin::And, ge, le)?;
                if *negated {
                    Self::Unary(Un::Not, Box::new(both))
                } else {
                    both
                }
            }
            Ast::InList {
                expr,
                list,
                negated,
            } => {
                let bound = bind(expr)?;
                let list = list.iter().map(bind).collect::<Result<Vec<_>>>()?;
                for item in &list {
                    compatible(bound.kind(), item.kind())?;
                }
                Self::In(Box::new(bound), list, *negated)
            }
            Ast::Like {
                negated,
                expr,
                pattern,
                escape_char: None,
            } => {
                let expr = bind(expr)?;
                let pattern = bind(pattern)?;
                if [expr.kind(), pattern.kind()]
                    .into_iter()
                    .flatten()
                    .any(|kind| kind.family() != Type::Text(None))
                {
                    return Err(Error::Invalid("LIKE requires text operands".into()));
                }
                Self::Like(Box::new(expr), Box::new(pattern), *negated)
            }
            Ast::Case {
                operand,
                conditions,
                results,
                else_result,
            } => {
                let operand = operand.as_deref().map(bind).transpose()?;
                let otherwise = else_result
                    .as_deref()
                    .map(bind)
                    .transpose()?
                    .unwrap_or(Self::Const(Value::Null));
                let mut kind = otherwise.kind().map(Type::family);
                let mut branches = Vec::new();
                for (condition, value) in conditions.iter().zip(results) {
                    let mut condition = bind(condition)?;
                    if let Some(operand) = &operand {
                        condition = Self::binary(Bin::Eq, operand.clone(), condition)?;
                    }
                    condition.require_boolean()?;
                    let value = bind(value)?;
                    if let Some(value_kind) = value.kind().map(Type::family) {
                        if kind.is_some_and(|kind| kind != value_kind) {
                            return Err(Error::Invalid(
                                "CASE results must have the same type".into(),
                            ));
                        }
                        kind = Some(value_kind);
                    }
                    branches.push((condition, value));
                }
                Self::Case(branches, Box::new(otherwise))
            }
            _ => return Err(unsupported(format!("expression {ast}"))),
        })
    }

    pub fn binary(op: Bin, left: Self, right: Self) -> Result<Self> {
        match op {
            Bin::And | Bin::Or => {
                left.require_boolean()?;
                right.require_boolean()?;
            }
            Bin::Eq | Bin::NotEq | Bin::Lt | Bin::LtEq | Bin::Gt | Bin::GtEq => {
                compatible(left.kind(), right.kind())?
            }
            Bin::Plus | Bin::Minus | Bin::Multiply | Bin::Divide | Bin::Modulo => {
                if [left.kind(), right.kind()]
                    .into_iter()
                    .flatten()
                    .any(|kind| !is_numeric(kind))
                {
                    return Err(Error::Invalid(
                        "arithmetic requires numeric operands".into(),
                    ));
                }
            }
            _ => return Err(unsupported(format!("binary operator {op}"))),
        }
        Ok(Self::Binary(op, Box::new(left), Box::new(right)))
    }

    pub fn kind(&self) -> Option<Type> {
        match self {
            Self::Const(value) => Type::of(value),
            Self::Col(_, kind) => Some(*kind),
            Self::Unary(Un::Not, _) | Self::IsNull(..) | Self::In(..) | Self::Like(..) => {
                Some(Type::Boolean)
            }
            Self::Case(branches, otherwise) => otherwise
                .kind()
                .or_else(|| branches.iter().find_map(|(_, expr)| expr.kind())),
            Self::Unary(_, operand) => operand.kind(),
            Self::Binary(op, left, right) => match op {
                Bin::Plus | Bin::Minus | Bin::Multiply | Bin::Divide | Bin::Modulo => {
                    let left = left.kind().map(Type::family);
                    let right = right.kind().map(Type::family);
                    if left == Some(Type::Double) || right == Some(Type::Double) {
                        Some(Type::Double)
                    } else {
                        left.or(right)
                    }
                }
                _ => Some(Type::Boolean),
            },
        }
    }

    pub fn require_boolean(&self) -> Result<()> {
        if self.kind().is_none_or(|kind| kind == Type::Boolean) {
            Ok(())
        } else {
            Err(Error::Invalid("predicate must be boolean".into()))
        }
    }

    pub fn eval(&self, row: &[Value]) -> Result<Value> {
        Ok(match self {
            Self::Const(value) => value.clone(),
            Self::Col(index, _) => row
                .get(*index)
                .ok_or_else(|| crate::error::corrupt("row does not match schema"))?
                .clone(),
            Self::IsNull(expr, negated) => {
                Value::Boolean((expr.eval(row)? == Value::Null) ^ *negated)
            }
            Self::Case(branches, otherwise) => {
                for (predicate, expr) in branches {
                    if predicate.eval(row)?.truth()? == Some(true) {
                        return expr.eval(row);
                    }
                }
                otherwise.eval(row)?
            }
            Self::Unary(op, expr) => match (op, expr.eval(row)?) {
                (_, Value::Null) => Value::Null,
                (Un::Not, Value::Boolean(value)) => Value::Boolean(!value),
                (Un::Plus, value) => value,
                (Un::Minus, Value::Integer(value)) => {
                    Value::Integer(value.checked_neg().ok_or_else(arithmetic_error)?)
                }
                (Un::Minus, Value::Real(value)) => Value::real(-value)?,
                _ => return Err(Error::Invalid("invalid unary operand".into())),
            },
            Self::Binary(op, left, right) if *op == Bin::And || *op == Bin::Or => {
                let dominant = *op == Bin::Or;
                let left = left.eval(row)?.truth()?;
                if left == Some(dominant) {
                    return Ok(Value::Boolean(dominant));
                }
                let right = right.eval(row)?.truth()?;
                if right == Some(dominant) {
                    Value::Boolean(dominant)
                } else if left.is_none() || right.is_none() {
                    Value::Null
                } else {
                    Value::Boolean(!dominant)
                }
            }
            Self::Binary(op, left, right) => binary_eval(op, left.eval(row)?, right.eval(row)?)?,
            Self::In(expr, list, negated) => {
                let value = expr.eval(row)?;
                if value == Value::Null {
                    return Ok(Value::Null);
                }
                let mut unknown = false;
                for item in list {
                    let item = item.eval(row)?;
                    if item == Value::Null {
                        unknown = true;
                    } else if value.compare(&item)?.is_eq() {
                        return Ok(Value::Boolean(!negated));
                    }
                }
                if unknown {
                    Value::Null
                } else {
                    Value::Boolean(*negated)
                }
            }
            Self::Like(expr, pattern, negated) => match (expr.eval(row)?, pattern.eval(row)?) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (Value::Text(value), Value::Text(pattern)) => {
                    Value::Boolean(like(&value, &pattern)? ^ *negated)
                }
                _ => return Err(Error::Invalid("LIKE requires text".into())),
            },
        })
    }
}

fn column(qualifier: Option<String>, id: &Ident, scope: &[Field]) -> Result<Expr> {
    let name = ident(id)?;
    let mut matches = scope.iter().enumerate().filter(|(_, field)| {
        field.name == name && qualifier.as_ref().is_none_or(|q| *q == field.qualifier)
    });
    let (slot, field) = matches
        .next()
        .ok_or_else(|| Error::NotFound(format!("column {id}")))?;
    if matches.next().is_some() {
        return Err(Error::Sql(format!("ambiguous column {id}")));
    }
    Ok(Expr::Col(slot, field.kind))
}

fn literal(value: &Literal, params: &[Value]) -> Result<Value> {
    Ok(match value {
        Literal::Null => Value::Null,
        Literal::Boolean(value) => Value::Boolean(*value),
        Literal::SingleQuotedString(value) | Literal::EscapedStringLiteral(value) => {
            Value::Text(value.clone())
        }
        Literal::Number(value, false) if value.contains(['.', 'e', 'E']) => Value::real(
            value
                .parse()
                .map_err(|_| Error::Invalid("invalid real literal".into()))?,
        )?,
        Literal::Number(value, false) => Value::Integer(
            value
                .parse()
                .map_err(|_| Error::Invalid("integer literal out of range".into()))?,
        ),
        Literal::HexStringLiteral(value) => {
            if !value.len().is_multiple_of(2) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::Invalid("invalid hexadecimal blob".into()));
            }
            Value::Blob(
                (0..value.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&value[i..i + 2], 16).expect("validated hex pair"))
                    .collect(),
            )
        }
        Literal::Placeholder(value) => {
            let index = value
                .strip_prefix('$')
                .and_then(|pos| pos.parse::<usize>().ok())
                .and_then(|pos| pos.checked_sub(1));
            match index
                .and_then(|pos| params.get(pos))
                .ok_or_else(|| Error::Invalid(format!("missing or invalid parameter {value}")))?
            {
                Value::Real(number) => Value::real(*number)?,
                value => value.clone(),
            }
        }
        _ => return Err(unsupported(format!("literal {value}"))),
    })
}

fn is_numeric(kind: Type) -> bool {
    [Type::BigInt, Type::Double].contains(&kind.family())
}

fn compatible(left: Option<Type>, right: Option<Type>) -> Result<()> {
    if let (Some(a), Some(b)) = (left, right)
        && a.family() != b.family()
        && !(is_numeric(a) && is_numeric(b))
    {
        return Err(Error::Invalid("incomparable SQL types".into()));
    }
    Ok(())
}

fn arithmetic_error() -> Error {
    Error::Invalid("arithmetic overflow or division by zero".into())
}

fn binary_eval(op: &Bin, left: Value, right: Value) -> Result<Value> {
    if left == Value::Null || right == Value::Null {
        return Ok(Value::Null);
    }
    if matches!(
        op,
        Bin::Eq | Bin::NotEq | Bin::Lt | Bin::LtEq | Bin::Gt | Bin::GtEq
    ) {
        let ordering = left.compare(&right)?;
        return Ok(Value::Boolean(match op {
            Bin::Eq => ordering.is_eq(),
            Bin::NotEq => ordering.is_ne(),
            Bin::Lt => ordering.is_lt(),
            Bin::LtEq => ordering.is_le(),
            Bin::Gt => ordering.is_gt(),
            Bin::GtEq => ordering.is_ge(),
            _ => unreachable!(),
        }));
    }
    if let (Value::Integer(a), Value::Integer(b)) = (&left, &right) {
        return Ok(Value::Integer(
            match op {
                Bin::Plus => a.checked_add(*b),
                Bin::Minus => a.checked_sub(*b),
                Bin::Multiply => a.checked_mul(*b),
                Bin::Divide => a.checked_div(*b),
                Bin::Modulo => a.checked_rem(*b),
                _ => return Err(unsupported("arithmetic operator")),
            }
            .ok_or_else(arithmetic_error)?,
        ));
    }
    let number = |value| match value {
        Value::Integer(value) => Ok(value as f64),
        Value::Real(value) => Ok(value),
        _ => Err(Error::Invalid(
            "arithmetic requires numeric operands".into(),
        )),
    };
    let (a, b) = (number(left)?, number(right)?);
    Value::real(match op {
        Bin::Plus => a + b,
        Bin::Minus => a - b,
        Bin::Multiply => a * b,
        Bin::Divide if b != 0.0 => a / b,
        Bin::Modulo if b != 0.0 => a % b,
        _ => return Err(arithmetic_error()),
    })
}

fn like(value: &str, pattern: &str) -> Result<bool> {
    if pattern.chars().count() > 256 {
        return Err(Error::Limit("LIKE pattern length"));
    }
    let value: Vec<_> = value.chars().collect();
    let mut states = vec![false; value.len() + 1];
    states[0] = true;
    for token in pattern.chars() {
        if token == '%' {
            for i in 1..states.len() {
                states[i] |= states[i - 1];
            }
        } else {
            for i in (1..states.len()).rev() {
                states[i] = states[i - 1] && (token == '_' || token == value[i - 1]);
            }
            states[0] = false;
        }
    }
    Ok(states[value.len()])
}
