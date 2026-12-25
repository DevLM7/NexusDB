use crate::error::{Error, Result, corrupt};
use crate::value::Value;

pub(crate) fn encode(row: &[Value], capacity: usize) -> Result<Vec<u8>> {
    let count = u16::try_from(row.len()).map_err(|_| Error::Limit("fields in a record"))?;
    let mut bytes = count.to_le_bytes().to_vec();
    for value in row {
        match value {
            Value::Null => bytes.push(0),
            Value::Boolean(value) => bytes.extend_from_slice(&[1, u8::from(*value)]),
            Value::Integer(value) => {
                bytes.push(2);
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            Value::Real(value) => {
                bytes.push(3);
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            Value::Text(value) => variable(&mut bytes, 4, value.as_bytes(), capacity)?,
            Value::Blob(value) => variable(&mut bytes, 5, value, capacity)?,
        }
        if bytes.len() > capacity {
            return Err(Error::Limit("record bytes"));
        }
    }
    Ok(bytes)
}

fn variable(bytes: &mut Vec<u8>, tag: u8, value: &[u8], capacity: usize) -> Result<()> {
    if value.len() > capacity.saturating_sub(bytes.len() + 3) {
        return Err(Error::Limit("record bytes"));
    }
    bytes.push(tag);
    bytes.extend_from_slice(&(value.len() as u16).to_le_bytes());
    bytes.extend_from_slice(value);
    Ok(())
}

fn read<'a>(data: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    let (prefix, rest) = data
        .split_at_checked(length)
        .ok_or_else(|| corrupt("truncated record field"))?;
    *data = rest;
    Ok(prefix)
}

pub(crate) fn decode(mut data: &[u8], columns: usize) -> Result<Vec<Value>> {
    let count = u16::from_le_bytes(read(&mut data, 2)?.try_into().unwrap()) as usize;
    if count != columns || count > 128 {
        return Err(corrupt("record column count differs from schema"));
    }
    let mut row = Vec::with_capacity(count);
    for _ in 0..count {
        let tag = read(&mut data, 1)?[0];
        row.push(match tag {
            0 => Value::Null,
            1 => Value::Boolean(match read(&mut data, 1)?[0] {
                0 => false,
                1 => true,
                _ => return Err(corrupt("invalid boolean field")),
            }),
            2 => Value::Integer(i64::from_le_bytes(read(&mut data, 8)?.try_into().unwrap())),
            3 => Value::real(f64::from_le_bytes(read(&mut data, 8)?.try_into().unwrap()))
                .map_err(|_| corrupt("invalid real field"))?,
            4 | 5 => {
                let len = u16::from_le_bytes(read(&mut data, 2)?.try_into().unwrap()) as usize;
                let bytes = read(&mut data, len)?;
                if tag == 5 {
                    Value::Blob(bytes.to_vec())
                } else {
                    Value::Text(
                        std::str::from_utf8(bytes)
                            .map_err(|_| corrupt("invalid UTF8 field"))?
                            .to_owned(),
                    )
                }
            }
            _ => return Err(corrupt("unknown record field tag")),
        });
    }
    if !data.is_empty() {
        return Err(corrupt("trailing record bytes"));
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_reject_every_truncated_prefix() {
        let row = vec![
            Value::Null,
            Value::Boolean(false),
            Value::Integer(i64::MIN),
            Value::Real(0.75),
            Value::Text("é\0".into()),
            Value::Blob(vec![0, 255]),
        ];
        let encoded = encode(&row, 8192).unwrap();
        assert_eq!(decode(&encoded, row.len()).unwrap(), row);
        for size in 0..encoded.len() {
            assert!(decode(&encoded[..size], row.len()).is_err());
        }
        assert!(encode(&row, encoded.len() - 1).is_err());
    }
}
