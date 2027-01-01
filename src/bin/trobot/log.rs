use super::{Result, display};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use trobot_protocol::device::crc16;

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

pub fn replay(path: &str) -> Result<()> {
    let mut input = BufReader::new(File::open(path)?);
    let mut magic = [0; MAGIC.len()];
    if input.read_exact(&mut magic).is_err() || magic != MAGIC {
        return Err("invalid log header at byte 0".into());
    }
    let mut out = io::stdout().lock();
    let mut offset = MAGIC.len() as u64;
    let mut buf = Vec::new();
    let mut hex = String::new();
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
        if data.is_empty() {
            writeln!(out, "{meta}")?;
        } else {
            display::payload(&mut hex, &[], data);
            writeln!(out, "{meta} {hex}")?;
        }
        offset += (buf.len() + 4) as u64;
    }
    if !ended {
        return Err(format!("log at byte {offset}: missing end record").into());
    }
    Ok(())
}
