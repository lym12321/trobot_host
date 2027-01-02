use std::fmt::Write;
use trobot_protocol::device::discovery::{Channel, Direction, Field, FieldType, Stats};

pub use trobot_protocol::device::discovery::format_uid as uid;

pub fn stats(board: &[u8; 12], stats: &Stats) {
    println!("{}  sessions={}", uid(board), stats.sessions);
    println!("TX      accepted={}  bytes={}  rejected={}  overwritten={}",
             stats.tx_accepted, stats.tx_bytes, stats.tx_rejected, stats.tx_overwritten);
    println!("RX      accepted={}  bytes={}  invalid={}", stats.rx_accepted, stats.rx_bytes, stats.rx_invalid);
}

pub fn channel(dir: Direction, ch: &Channel) {
    let label = if dir == Direction::Tx { "TX" } else { "RX" };
    println!("{label} {}  {}  {} B", ch.id, ch.name, ch.size);
}

pub fn empty_channels() {
    eprintln!("board online, no channels registered by the firmware");
}

pub fn missing_channel(dir: Direction, name: &str, other: bool) -> String {
    match (dir, other) {
        (Direction::Tx, true) => format!("'{name}' is RX (board input), use send to write or observe via trobotd"),
        (Direction::Rx, true) => format!("'{name}' is TX (board output), use recv"),
        (Direction::Tx, false) => format!("no TX channel '{name}'"),
        (Direction::Rx, false) => format!("no RX channel '{name}'"),
    }
}

pub fn schema(fields: &[Field]) {
    if fields.is_empty() {
        println!("  NO_SCHEMA");
    }
    for field in fields {
        let kind = format!("{:?}", field.kind).to_ascii_lowercase();
        print!("  +{}  {}  {kind}", field.offset, field.name);
        if field.count > 1 {
            print!("[{}]", field.count);
        }
        println!();
    }
}

pub fn payload(out: &mut String, fields: &[Field], data: &[u8]) {
    use FieldType::*;
    out.clear();
    if fields.is_empty() {
        for byte in data {
            write!(out, "{byte:02x}").unwrap();
        }
        return;
    }
    for field in fields {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&field.name);
        out.push('=');
        if field.count > 1 {
            out.push('[');
        }
        // Discovery 已校验字段范围，调用方按当前目录核对整帧长度。
        let mut bytes = &data[usize::from(field.offset)..];
        for i in 0..field.count {
            if i > 0 {
                out.push_str(", ");
            }
            macro_rules! scalar {
                ($ty:ty) => {{
                    let (value, rest) = bytes.split_first_chunk().unwrap();
                    bytes = rest;
                    write!(out, "{}", <$ty>::from_le_bytes(*value)).unwrap();
                }};
            }
            match field.kind {
                U8 => scalar!(u8),
                I8 => scalar!(i8),
                U16 => scalar!(u16),
                I16 => scalar!(i16),
                U32 => scalar!(u32),
                I32 => scalar!(i32),
                U64 => scalar!(u64),
                I64 => scalar!(i64),
                F32 => scalar!(f32),
                F64 => scalar!(f64),
            }
        }
        if field.count > 1 {
            out.push(']');
        }
    }
}

#[test]
fn decode_fields_by_offset_and_fall_back_to_bytes() {
    let data = [0xfe, 0xff, 0x34, 0x12, 0x55, 0x55, 0x55, 0x55, 0, 0, 0, 0xbf];
    let fields = [
        Field { name: "gain".into(), kind: FieldType::F32, offset: 8, count: 1 },
        Field { name: "xy".into(), kind: FieldType::I16, offset: 0, count: 2 },
    ];
    let mut line = String::new();
    payload(&mut line, &fields, &data);
    assert_eq!(line, "gain=-0.5 xy=[-2, 4660]");
    payload(&mut line, &[], &data);
    assert_eq!(line, "feff341255555555000000bf");
}
