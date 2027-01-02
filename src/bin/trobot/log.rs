use super::{Result, display};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use trobot_protocol::device::crc16;
use trobot_protocol::device::discovery::{Channel, Direction, Field, Fields, Progress};

const MAGIC: &[u8] = b"TROBOT\x01\n";

#[cfg(target_os = "linux")]
pub struct Log {
    file: File,
    buffer: Vec<u8>,
    pub rx_failures: bool,
}

#[cfg(target_os = "linux")]
impl Log {
    pub fn create(path: &str) -> io::Result<Self> {
        let mut file = File::create_new(path)?;
        file.write_all(MAGIC)?;
        Ok(Self { file, buffer: Vec::new(), rx_failures: true })
    }

    // u16 长度 | ASCII 元数据 | 00 | 可选原始字节 | CRC16_LE，长度包含分隔符。
    pub fn entry(&mut self, meta: std::fmt::Arguments<'_>, bytes: &[u8]) -> io::Result<()> {
        self.buffer.clear();
        self.buffer.extend([0, 0]);
        self.buffer.write_fmt(meta)?;
        self.buffer.push(0);
        self.buffer.extend_from_slice(bytes);
        let length = u16::try_from(self.buffer.len() - 2).map_err(io::Error::other)?;
        self.buffer[..2].copy_from_slice(&length.to_le_bytes());
        let crc = crc16(self.buffer.iter().copied());
        self.buffer.extend(crc.to_le_bytes());
        self.file.write_all(&self.buffer)
    }
}

fn read_entry(input: &mut impl Read, buffer: &mut Vec<u8>) -> Result<bool> {
    let mut header = [0; 2];
    if input.read(&mut header[..1])? == 0 {
        return Ok(false);
    }
    input.read_exact(&mut header[1..])?;
    buffer.resize(usize::from(u16::from_le_bytes(header)), 0);
    input.read_exact(buffer)?;
    let mut crc = [0; 2];
    input.read_exact(&mut crc)?;
    if u16::from_le_bytes(crc) != crc16(header.into_iter().chain(buffer.iter().copied())) {
        return Err("CRC mismatch".into());
    }
    Ok(true)
}

#[derive(Default)]
struct Catalog {
    generation: u32,
    channels: Vec<(Direction, Channel, Vec<Field>)>,
    pending: Fields,
}

impl Catalog {
    fn fields(&mut self, meta: &str, data: &[u8]) -> Result<&[Field]> {
        let mut words = meta.split_ascii_whitespace();
        let mut next = || words.next().ok_or("incomplete metadata");
        match next()? {
            "session" => {
                self.generation = next()?.parse()?;
                self.channels.clear();
            }
            "channel" => {
                let dir = match next()? {
                    "Tx" => Direction::Tx,
                    "Rx" => Direction::Rx,
                    _ => return Err("invalid channel direction".into()),
                };
                let ch = Channel { id: next()?.parse()?, name: next()?.into(), size: next()?.parse()? };
                self.channels.push((dir, ch, Vec::new()));
                self.pending = Fields::default();
            }
            "schema" => {
                let (dir, ch, fields) = self.channels.last_mut().ok_or("schema without channel")?;
                if !fields.is_empty() {
                    return Err("extra schema entry".into());
                }
                if let Progress::Ready(table) = self.pending.push(*dir, ch, data).map_err(|_| "invalid schema")? {
                    *fields = table;
                    return Ok(fields);
                }
            }
            stage @ ("TX" | "RX") => {
                let dir = if stage == "TX" { Direction::Tx } else { Direction::Rx };
                next()?; // received / queued
                let generation: u32 = next()?.parse()?;
                next()?; // mono_ns
                let name = next()?;
                // 只按同一会话、方向、名称和长度的已校验字段表解析。
                if generation == self.generation && let Some((_, _, fields)) = self.channels.iter().find(
                    |(d, ch, _)| *d == dir && ch.name == name && usize::from(ch.size) == data.len()
                ) {
                    return Ok(fields);
                }
            }
            _ => {}
        }
        Ok(&[])
    }
}

pub fn replay(path: &str, schema: bool) -> Result<()> {
    let mut input = BufReader::new(File::open(path)?);
    let mut magic = [0; MAGIC.len()];
    if input.read_exact(&mut magic).is_err() || magic != MAGIC {
        return Err("invalid log header at byte 0".into());
    }
    let mut out = io::stdout().lock();
    let mut offset = MAGIC.len() as u64;
    let mut buf = Vec::new();
    let mut line = String::new();
    let mut catalog = Catalog::default();
    let mut samples = 0usize;
    let mut ended = false;
    while read_entry(&mut input, &mut buf).map_err(|e| format!("log at byte {offset}: {e}"))? {
        if ended {
            return Err(format!("log at byte {offset}: data after end record").into());
        }
        let split = buf.iter().position(|&b| b == 0)
            .ok_or_else(|| format!("missing metadata at byte {offset}"))?;
        let meta = str::from_utf8(&buf[..split]).map_err(|_| format!("invalid metadata at byte {offset}"))?;
        let data = &buf[split + 1..];
        if let Some(count) = meta.strip_prefix("end ") {
            if !data.is_empty() || count.parse().ok() != Some(samples) {
                return Err(format!("log at byte {offset}: invalid end record").into());
            }
            ended = true;
        } else if meta.starts_with("TX received ") || meta.starts_with("RX queued ") {
            samples += 1;
        }
        let fields = if schema {
            catalog.fields(meta, data).map_err(|e| format!("log at byte {offset}: {e}"))?
        } else {
            &[]
        };
        if schema && meta == "schema" {
            if !fields.is_empty() {
                display::schema(fields);
            }
        } else if data.is_empty() {
            writeln!(out, "{meta}")?;
        } else {
            display::payload(&mut line, fields, data);
            writeln!(out, "{meta} {line}")?;
        }
        offset += (buf.len() + 4) as u64;
    }
    if !ended {
        return Err(format!("log at byte {offset}: missing end record").into());
    }
    Ok(())
}

#[test]
fn replay_uses_only_the_matching_session_direction_and_size() {
    let mut catalog = Catalog::default();
    catalog.fields("session 1 0034002E3438511535313039 chassis 1 1", &[]).unwrap();
    catalog.fields("channel Tx 1 speed 4 true", &[]).unwrap();
    let field = [0, 1, 0, 0, 0, 1, 0, 9, 0, 0, 1, 0, 1, b'x'];
    catalog.fields("schema", &field).unwrap();
    let sample = "TX received 1 2 speed";
    assert_eq!(catalog.fields(sample, &[0; 4]).unwrap()[0].name, "x");
    assert!(catalog.fields(sample, &[0; 3]).unwrap().is_empty());
    assert!(catalog.fields("RX queued 1 2 speed", &[0; 4]).unwrap().is_empty());
    assert!(catalog.fields("TX received 2 3 speed", &[0; 4]).unwrap().is_empty());
    catalog.fields("session 2 0034002E3438511535313039 chassis 3 3", &[]).unwrap();
    assert!(catalog.fields("TX received 2 4 speed", &[0; 4]).unwrap().is_empty());
}
