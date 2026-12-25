use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, fmt};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Value {
    Null,
    Boolean(bool),
    Integer(#[serde(with = "integer_wire")] i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

mod integer_wire {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.collect_str(value)
        } else {
            value.serialize(serializer)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        if deserializer.is_human_readable() {
            String::deserialize(deserializer)?
                .parse()
                .map_err(serde::de::Error::custom)
        } else {
            i64::deserialize(deserializer)
        }
    }
}

impl Value {
    pub fn real(number: f64) -> Result<Self> {
        if !number.is_finite() {
            return Err(Error::Invalid("non-finite number".into()));
        }
        Ok(Self::Real(if number == 0.0 { 0.0 } else { number }))
    }

    pub(crate) fn compare(&self, other: &Self) -> Result<Ordering> {
        match (self, other) {
            (Self::Integer(a), Self::Real(b)) => Ok(compare_int_real(*a, *b)),
            (Self::Real(a), Self::Integer(b)) => Ok(compare_int_real(*b, *a).reverse()),
            _ if self.family() == other.family() => Ok(self.cmp(other)),
            _ => Err(Error::Invalid("incomparable SQL types".into())),
        }
    }

    fn family(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Boolean(_) => 1,
            Self::Integer(_) => 2,
            Self::Real(_) => 3,
            Self::Text(_) => 4,
            Self::Blob(_) => 5,
        }
    }

    pub(crate) fn key(&self, output: &mut Vec<u8>) {
        output.push(self.family());
        match self {
            Self::Null => {}
            Self::Boolean(value) => output.push(u8::from(*value)),
            Self::Integer(value) => {
                output.extend_from_slice(&((*value as u64) ^ (1 << 63)).to_be_bytes())
            }
            Self::Real(value) => {
                let bits = real_bits(*value);
                let ordered = if bits >> 63 == 0 {
                    bits ^ (1 << 63)
                } else {
                    !bits
                };
                output.extend_from_slice(&ordered.to_be_bytes());
            }
            Self::Text(value) => escaped_key(value.as_bytes(), output),
            Self::Blob(value) => escaped_key(value, output),
        }
    }

    pub(crate) fn truth(&self) -> Result<Option<bool>> {
        match self {
            Self::Null => Ok(None),
            Self::Boolean(b) => Ok(Some(*b)),
            _ => Err(Error::Invalid("predicate must be boolean".into())),
        }
    }
}

fn real_bits(value: f64) -> u64 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn compare_int_real(integer: i64, real: f64) -> Ordering {
    if real >= -(i64::MIN as f64) {
        return Ordering::Less;
    }
    if real < i64::MIN as f64 {
        return Ordering::Greater;
    }
    let truncated = real as i64;
    integer.cmp(&truncated).then_with(|| match real.fract() {
        fraction if fraction < 0.0 => Ordering::Greater,
        fraction if fraction > 0.0 => Ordering::Less,
        _ => Ordering::Equal,
    })
}

fn escaped_key(data: &[u8], output: &mut Vec<u8>) {
    for &byte in data {
        output.push(byte);
        if byte == 0 {
            output.push(255);
        }
    }
    output.extend_from_slice(&[0, 0]);
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Boolean(a), Self::Boolean(b)) => a.cmp(b),
            (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
            (Self::Real(a), Self::Real(b)) => {
                f64::from_bits(real_bits(*a)).total_cmp(&f64::from_bits(real_bits(*b)))
            }
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Blob(a), Self::Blob(b)) => a.cmp(b),
            _ => self.family().cmp(&other.family()),
        }
    }
}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Value {}

impl fmt::Display for Value {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => out.write_str("NULL"),
            Self::Boolean(value) => write!(out, "{value}"),
            Self::Integer(value) => write!(out, "{value}"),
            Self::Real(value) => write!(out, "{value}"),
            Self::Text(value) => out.write_str(value),
            Self::Blob(value) => {
                for byte in value {
                    write!(out, "{byte:02x}")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum Type {
    Boolean,
    SmallInt,
    Integer,
    BigInt,
    Real,
    Double,
    Text(Option<u64>),
    Blob,
}

impl Type {
    pub fn of(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Null => return None,
            Value::Boolean(_) => Self::Boolean,
            Value::Integer(_) => Self::BigInt,
            Value::Real(_) => Self::Double,
            Value::Text(_) => Self::Text(None),
            Value::Blob(_) => Self::Blob,
        })
    }

    pub fn family(self) -> Self {
        match self {
            Self::SmallInt | Self::Integer => Self::BigInt,
            Self::Real => Self::Double,
            Self::Text(_) => Self::Text(None),
            _ => self,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Boolean => "BOOLEAN",
            Self::SmallInt => "SMALLINT",
            Self::Integer => "INTEGER",
            Self::BigInt => "BIGINT",
            Self::Real => "REAL",
            Self::Double => "DOUBLE PRECISION",
            Self::Text(None) => "TEXT",
            Self::Blob => "BLOB",
            Self::Text(Some(len)) => return format!("VARCHAR({len})"),
        }
        .into()
    }

    pub fn coerce(self, value: Value) -> Result<Value> {
        match (self, value) {
            (_, Value::Null) => Ok(Value::Null),
            (Self::SmallInt, Value::Integer(value)) if i16::try_from(value).is_ok() => {
                Ok(Value::Integer(value))
            }
            (Self::Integer, Value::Integer(value)) if i32::try_from(value).is_ok() => {
                Ok(Value::Integer(value))
            }
            (Self::BigInt, Value::Integer(value)) => Ok(Value::Integer(value)),
            (Self::Real, Value::Integer(value)) => Value::real(f64::from(value as f32)),
            (Self::Real, Value::Real(value)) => Value::real(f64::from(value as f32)),
            (Self::Double, Value::Integer(value)) => Value::real(value as f64),
            (Self::Double, Value::Real(value)) => Value::real(value),
            (Self::Text(max), Value::Text(value))
                if max.is_none_or(|max| value.chars().count() as u64 <= max) =>
            {
                Ok(Value::Text(value))
            }
            (Self::Boolean, value @ Value::Boolean(_)) | (Self::Blob, value @ Value::Blob(_)) => {
                Ok(value)
            }
            (kind, _) => Err(Error::Invalid(format!(
                "value does not fit {}",
                kind.label()
            ))),
        }
    }
}
