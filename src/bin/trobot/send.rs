use super::Result;
use std::collections::HashMap;
use trobot_protocol::device::discovery::{Channel, Field, FieldType};

pub fn hex(text: &str) -> Result<Vec<u8>> {
    if text.is_empty() || text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected pairs of hex digits, e.g. 0100ff".into());
    }
    (0..text.len()).step_by(2)
        .map(|i| Ok(u8::from_str_radix(&text[i..i + 2], 16)?)).collect()
}

pub fn encode(ch: &Channel, args: &[&str], schema: impl FnOnce() -> Result<Vec<Field>>) -> Result<Vec<u8>> {
    let size = usize::from(ch.size);
    if let ["--raw", text] = args {
        if text.len() != 2 * size {
            return Err(format!("{} expects {size} bytes as {} hex digits", ch.name, 2 * size).into());
        }
        return hex(text);
    }

    let mut values = HashMap::new();
    for arg in args {
        let (key, value) = arg.split_once('=').ok_or("expected FIELD=VALUE or --raw HEX")?;
        if values.insert(key, value).is_some() {
            return Err(format!("duplicate field {key}").into());
        }
    }
    let mut fields = schema()?;
    fields.sort_unstable_by_key(|field| field.offset);
    let mut data = Vec::with_capacity(size);
    let incomplete = "schema does not cover the entire payload, use --raw HEX";
    for field in &fields {
        if data.len() != usize::from(field.offset) {
            return Err(incomplete.into());
        }
        let value = values.remove(field.name.as_str()).ok_or_else(|| {
            let expected = fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ");
            format!("{}: missing field {} (expected {expected})", ch.name, field.name)
        })?;
        if value.split(',').count() != usize::from(field.count) {
            return Err(format!("{} expects {} values", field.name, field.count).into());
        }
        for item in value.split(',') {
            let invalid = || format!("invalid {:?} for {}: {item}", field.kind, field.name);
            macro_rules! scalar {
                ($ty:ty) => { item.parse::<$ty>().map_err(|_| invalid())? };
            }
            macro_rules! float {
                ($ty:ty) => {{
                    let number = scalar!($ty);
                    if !number.is_finite() {
                        return Err(invalid().into());
                    }
                    data.extend(number.to_le_bytes());
                }};
            }
            use FieldType::*;
            match field.kind {
                U8 => data.push(scalar!(u8)),
                I8 => data.extend(scalar!(i8).to_le_bytes()),
                U16 => data.extend(scalar!(u16).to_le_bytes()),
                I16 => data.extend(scalar!(i16).to_le_bytes()),
                U32 => data.extend(scalar!(u32).to_le_bytes()),
                I32 => data.extend(scalar!(i32).to_le_bytes()),
                U64 => data.extend(scalar!(u64).to_le_bytes()),
                I64 => data.extend(scalar!(i64).to_le_bytes()),
                F32 => float!(f32),
                F64 => float!(f64),
            }
        }
    }
    if data.len() != size {
        return Err(incomplete.into());
    }
    if let Some(key) = values.keys().next() {
        return Err(format!("unknown field {key}").into());
    }
    Ok(data)
}

#[test]
fn command_bytes_follow_the_schema_and_reject_partial_writes() {
    let ch = Channel { id: 1, name: "cmd".into(), size: 8 };
    let fields = || Ok(vec![
        Field { name: "gain".into(), kind: FieldType::F32, offset: 4, count: 1 },
        Field { name: "xy".into(), kind: FieldType::I16, offset: 0, count: 2 },
    ]);
    let expected = [0xfe, 0xff, 0x34, 0x12, 0, 0, 0, 0xbf];
    assert_eq!(encode(&ch, &["gain=-0.5", "xy=-2,4660"], fields).unwrap(), expected);
    assert_eq!(encode(&ch, &["--raw", "feff3412000000bf"], || unreachable!()).unwrap(), expected);
    for args in [["xy=1", "gain=1"], ["xy=1,32768", "gain=1"], ["xy=1,2", "gain=1e90"],
                 ["xy=1,2", "xy=2,3"], ["xy=1,2", "g=1"], ["--raw", "00"]] {
        assert!(encode(&ch, &args, fields).is_err());
    }
    let partial = || Ok(vec![Field { name: "x".into(), kind: FieldType::I32, offset: 0, count: 1 }]);
    assert!(encode(&ch, &["x=1"], partial).is_err());
}
