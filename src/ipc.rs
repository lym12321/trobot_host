pub use crate::device::discovery::Direction;
use crate::valid_name;

const HEADER: usize = 12;
const MAX_BODY: usize = 65536;
pub const MAX_FRAME: usize = HEADER + MAX_BODY;
pub const INVALID: u16 = 1;
pub const NOT_FOUND: u16 = 2;
pub const AMBIGUOUS: u16 = 3;
pub const BUSY: u16 = 4;
pub const OFFLINE: u16 = 5;
pub const SIZE: u16 = 6;
pub const STALE: u16 = 7;
pub const NO_SCHEMA: u16 = 8;
pub const IO: u16 = 10;

const LIST: u8 = 0x01;
const OPEN: u8 = 0x02;
const CHANNEL: u8 = 0x03;
const SUBSCRIBE: u8 = 0x04;
const OBSERVE: u8 = 0x05;
const ACQUIRE: u8 = 0x06;
const CLOSE: u8 = 0x07;
const WRITE: u8 = 0x08;
const SCHEMA: u8 = 0x09;
const STATS: u8 = 0x0a;
const CATALOG: u8 = 0x0b;
const DATA: u8 = 0x40;
const STATE: u8 = 0x41;
const INVALIDATED: u8 = 0x42;
const WRITE_FAILED: u8 = 0x43;
const RX_FAILED: u8 = 0x44;
const LIST_ACK: u8 = LIST | 0x80;
const OPEN_ACK: u8 = OPEN | 0x80;
const CHANNEL_ACK: u8 = CHANNEL | 0x80;
const SUBSCRIBE_ACK: u8 = SUBSCRIBE | 0x80;
const OBSERVE_ACK: u8 = OBSERVE | 0x80;
const ACQUIRE_ACK: u8 = ACQUIRE | 0x80;
const CLOSE_ACK: u8 = CLOSE | 0x80;
const WRITE_ACK: u8 = WRITE | 0x80;
const SCHEMA_ACK: u8 = SCHEMA | 0x80;
const STATS_ACK: u8 = STATS | 0x80;
const CATALOG_ACK: u8 = CATALOG | 0x80;

pub fn socket_path() -> std::io::Result<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| std::io::Error::other("XDG_RUNTIME_DIR is unset"))?;
    Ok(std::path::PathBuf::from(dir).join("trobot/trobotd.sock"))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Header,
    Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Queue = 0,
    Latest = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    pub request: u32,
    pub op: Operation<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation<'a> {
    List,
    ListTransports,
    Channel { dir: Direction, name: &'a str },
    Catalog { dir: Direction, id: u16 },
    Schema { dir: Direction, name: &'a str, index: u16 },
    OpenName(&'a str),
    OpenUid(&'a [u8; 12]),
    Subscribe { name: &'a str, mode: Mode },
    SubscribeBytes,
    Observe { name: &'a str, mode: Mode },
    RecordRx(&'a str),
    Acquire(&'a str),
    AcquireBytes,
    Close(u32),
    Write { generation: u32, handle: u32, data: &'a [u8] },
    Stats,
    StatsAfter(u64),
    Listed(&'a [u8]),
    ChannelInfo { generation: u32, id: u16, size: u16 },
    Entry { dir: Direction, id: u16, size: u16, name: &'a str },
    Field(&'a [u8]),
    Opened { uid: &'a [u8; 12], generation: u32 },
    Subscribed { handle: u32, size: u16 },
    Observed { handle: u32, size: u16 },
    Acquired { handle: u32, size: u16 },
    Closed,
    /// daemon 已将写入排入设备队列。
    Written,
    Counters { device: &'a [u8; 32], queue_drop: u64, latest_overwrite: u64, write_failed: u64 },
    ListError(u16),
    ChannelError(u16),
    CatalogError(u16),
    SchemaError(u16),
    OpenError(u16),
    SubscribeError(u16),
    ObserveError(u16),
    AcquireError(u16),
    CloseError(u16),
    WriteError(u16),
    StatsError(u16),
    Data { generation: u32, handle: u32, host_mono_ns: u64, data: &'a [u8] },
    State { generation: u32, online: bool },
    Invalidated(u32),
    WriteFailed { generation: u32, request: u32, handle: u32 },
    RxFailed { generation: u32, handle: u32, queued_ns: u64, failed_ns: u64, request: u32, writer: u32 },
}

fn name(bytes: &[u8]) -> Result<&str, Error> {
    let (&len, text) = bytes.split_first().ok_or(Error::Body)?;
    let text = str::from_utf8(text).map_err(|_| Error::Body)?;
    if len as usize != text.len() || !valid_name(text) {
        return Err(Error::Body);
    }
    Ok(text)
}

fn direction(dir: u8) -> Result<Direction, Error> {
    match dir {
        0 => Ok(Direction::Tx),
        1 => Ok(Direction::Rx),
        _ => Err(Error::Body),
    }
}

pub struct DeviceInfo<'a> {
    pub uid: &'a [u8; 12],
    pub name: &'a str,
    pub online: bool,
    pub transport: Option<&'static str>,
}

pub fn list_body(devices: &[DeviceInfo<'_>]) -> Result<Vec<u8>, Error> {
    let count = u16::try_from(devices.len()).map_err(|_| Error::Body)?;
    let mut body = count.to_le_bytes().to_vec();
    for dev in devices {
        if !valid_name(dev.name) || body.len() + 14 + dev.name.len() > MAX_BODY {
            return Err(Error::Body);
        }
        body.extend(dev.uid);
        body.push(dev.name.len() as u8);
        body.extend_from_slice(dev.name.as_bytes());
        let link = match dev.transport {
            None => 0,
            Some("bulk") => 1,
            Some("cdc") => 2,
            Some("serial") => 3,
            _ => return Err(Error::Body),
        };
        body.push(link << 1 | dev.online as u8);
    }
    Ok(body)
}

fn parse_list<'a>(body: &'a [u8], mut visit: impl FnMut(DeviceInfo<'a>)) -> Result<(), Error> {
    let (count, mut rest) = body.split_first_chunk::<2>().ok_or(Error::Body)?;
    for _ in 0..u16::from_le_bytes(*count) {
        let (uid, text) = rest.split_first_chunk::<12>().ok_or(Error::Body)?;
        let len = *text.first().ok_or(Error::Body)? as usize;
        let (text, tail) = text.split_at_checked(1 + len).ok_or(Error::Body)?;
        let (flags, tail) = tail.split_first().ok_or(Error::Body)?;
        let transport = match flags >> 1 {
            0 => None,
            1 => Some("bulk"),
            2 => Some("cdc"),
            3 => Some("serial"),
            _ => return Err(Error::Body),
        };
        visit(DeviceInfo { uid, name: name(text)?, online: flags & 1 != 0, transport });
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(Error::Body);
    }
    Ok(())
}

pub fn devices(body: &[u8]) -> Result<Vec<DeviceInfo<'_>>, Error> {
    let mut entries = Vec::new();
    parse_list(body, |dev| entries.push(dev))?;
    Ok(entries)
}

fn channel_info(bytes: &[u8]) -> Result<(u16, u16), Error> {
    let [a, b, c, d] = bytes else { return Err(Error::Body) };
    let id = u16::from_le_bytes([*a, *b]);
    let size = u16::from_le_bytes([*c, *d]);
    if id == 0 || size == 0 {
        return Err(Error::Body);
    }
    Ok((id, size))
}

fn field_body(body: &[u8]) -> Result<(), Error> {
    let (info, text) = body.split_first_chunk::<12>().ok_or(Error::Body)?;
    let index = u16::from_le_bytes([info[3], info[4]]);
    let total = u16::from_le_bytes([info[5], info[6]]);
    if info[0] > 1 || info[1..3] == [0, 0] || index >= total || total > 255
        || !(1..=10).contains(&info[7]) || info[10..12] == [0, 0]
    {
        return Err(Error::Body);
    }
    name(text)?;
    Ok(())
}

fn failure(op: u8, status: u16) -> Result<Operation<'static>, Error> {
    use Operation::*;
    Ok(match op {
        LIST => ListError(status),
        CHANNEL => ChannelError(status),
        CATALOG => CatalogError(status),
        SCHEMA => SchemaError(status),
        OPEN => OpenError(status),
        SUBSCRIBE => SubscribeError(status),
        OBSERVE => ObserveError(status),
        ACQUIRE => AcquireError(status),
        CLOSE => CloseError(status),
        WRITE => WriteError(status),
        STATS => StatsError(status),
        _ => return Err(Error::Header),
    })
}

impl<'a> Frame<'a> {
    /// 阻塞读取恰好一帧，返回的消息借用调用方的缓冲。
    pub fn read_from(reader: &mut impl std::io::Read, buf: &'a mut Vec<u8>) -> std::io::Result<Self> {
        Self::read_with_opcode(reader, buf).map(|(frame, _)| frame)
    }

    pub(crate) fn read_with_opcode(
        reader: &mut impl std::io::Read, buf: &'a mut Vec<u8>,
    ) -> std::io::Result<(Self, u8)> {
        use std::io::ErrorKind::InvalidData;
        buf.resize(HEADER, 0);
        reader.read_exact(buf)?;
        let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        if len > MAX_BODY {
            return Err(InvalidData.into());
        }
        buf.resize(HEADER + len, 0);
        reader.read_exact(&mut buf[HEADER..])?;
        let frame = Self::decode(&mut buf.as_slice()).map_err(|_| InvalidData)?.ok_or(InvalidData)?;
        Ok((frame, buf[5]))
    }

    /// 用已解析请求的原始帧头回复错误，包括帧体非法的情况。
    pub fn error_reply(raw: &[u8], status: u16) -> Result<Self, Error> {
        let header = raw.first_chunk::<HEADER>().ok_or(Error::Header)?;
        Ok(Self {
            request: u32::from_le_bytes(header[8..].try_into().unwrap()),
            op: failure(header[5], status)?,
        })
    }

    pub fn encode(self) -> Result<Vec<u8>, Error> {
        use Operation::*;

        let (op, status, size) = match self.op {
            List => (LIST, 0, 0),
            ListTransports => (LIST, 0, 1),
            Channel { name, .. } if valid_name(name) => (CHANNEL, 0, 2 + name.len()),
            Catalog { .. } => (CATALOG, 0, 3),
            Schema { name, .. } if valid_name(name) => (SCHEMA, 0, 4 + name.len()),
            OpenName(name) if valid_name(name) => (OPEN, 0, 2 + name.len()),
            OpenUid(_) => (OPEN, 0, 13),
            Subscribe { name, .. } if valid_name(name) => (SUBSCRIBE, 0, 2 + name.len()),
            SubscribeBytes => (SUBSCRIBE, 0, 0),
            Observe { name, .. } | RecordRx(name) if valid_name(name) => (OBSERVE, 0, 2 + name.len()),
            Acquire(name) if valid_name(name) => (ACQUIRE, 0, 1 + name.len()),
            AcquireBytes => (ACQUIRE, 0, 0),
            Close(_) => (CLOSE, 0, 4),
            Stats => (STATS, 0, 0),
            StatsAfter(_) => (STATS, 0, 8),
            Write { data, .. } if (1..=MAX_BODY - 8).contains(&data.len()) => {
                (WRITE, 0, 8 + data.len())
            }
            Listed(body) if body.len() <= MAX_BODY => {
                parse_list(body, |_| {})?;
                (LIST_ACK, 0, body.len())
            }
            ChannelInfo { id, size, .. } if id != 0 && size != 0 => (CHANNEL_ACK, 0, 8),
            Entry { id, size, name, .. } if id != 0 && size != 0 && valid_name(name) => {
                (CATALOG_ACK, 0, 6 + name.len())
            }
            Field(body) => {
                field_body(body)?;
                (SCHEMA_ACK, 0, body.len())
            }
            Opened { .. } => (OPEN_ACK, 0, 16),
            Subscribed { .. } => (SUBSCRIBE_ACK, 0, 6),
            Observed { .. } => (OBSERVE_ACK, 0, 6),
            Acquired { .. } => (ACQUIRE_ACK, 0, 6),
            Closed => (CLOSE_ACK, 0, 0),
            Written => (WRITE_ACK, 0, 0),
            Counters { .. } => (STATS_ACK, 0, 56),
            ListError(status @ 1..=10) => (LIST_ACK, status, 0),
            ChannelError(status @ 1..=10) => (CHANNEL_ACK, status, 0),
            CatalogError(status @ 1..=10) => (CATALOG_ACK, status, 0),
            SchemaError(status @ 1..=10) => (SCHEMA_ACK, status, 0),
            OpenError(status @ 1..=10) => (OPEN_ACK, status, 0),
            SubscribeError(status @ 1..=10) => (SUBSCRIBE_ACK, status, 0),
            ObserveError(status @ 1..=10) => (OBSERVE_ACK, status, 0),
            AcquireError(status @ 1..=10) => (ACQUIRE_ACK, status, 0),
            CloseError(status @ 1..=10) => (CLOSE_ACK, status, 0),
            WriteError(status @ 1..=10) => (WRITE_ACK, status, 0),
            StatsError(status @ 1..=10) => (STATS_ACK, status, 0),
            Data { data, .. } if (1..=MAX_BODY - 16).contains(&data.len()) => {
                (DATA, 0, 16 + data.len())
            }
            State { .. } => (STATE, 0, 5),
            Invalidated(_) => (INVALIDATED, 0, 4),
            WriteFailed { .. } => (WRITE_FAILED, IO, 12),
            RxFailed { .. } => (RX_FAILED, IO, 32),
            _ => return Err(Error::Body),
        };
        if (self.request == 0) != (DATA..=RX_FAILED).contains(&op) {
            return Err(Error::Header);
        }
        let mut out = Vec::with_capacity(HEADER + size);
        out.extend((size as u32).to_le_bytes());
        out.extend([1, op]);
        out.extend(status.to_le_bytes());
        out.extend(self.request.to_le_bytes());
        match self.op {
            ListTransports => out.push(1),
            Listed(body) | Field(body) => out.extend_from_slice(body),
            Channel { dir, name } | Schema { dir, name, .. } => {
                out.extend([dir as u8, name.len() as u8]);
                out.extend_from_slice(name.as_bytes());
                if let Schema { index, .. } = self.op {
                    out.extend(index.to_le_bytes());
                }
            }
            ChannelInfo { generation, id, size } => {
                out.extend(generation.to_le_bytes());
                out.extend(id.to_le_bytes());
                out.extend(size.to_le_bytes());
            }
            Catalog { dir, id } | Entry { dir, id, .. } => {
                out.push(dir as u8);
                out.extend(id.to_le_bytes());
                if let Entry { size, name, .. } = self.op {
                    out.extend(size.to_le_bytes());
                    out.push(name.len() as u8);
                    out.extend_from_slice(name.as_bytes());
                }
            }
            OpenName(name) | Subscribe { name, .. } | Observe { name, .. } | RecordRx(name) | Acquire(name) => {
                if op == OPEN {
                    out.push(0);
                }
                out.push(name.len() as u8);
                out.extend_from_slice(name.as_bytes());
                match self.op {
                    Subscribe { mode, .. } | Observe { mode, .. } => out.push(mode as u8),
                    RecordRx(_) => out.push(2),
                    _ => {}
                }
            }
            StatsAfter(queued_ns) => out.extend(queued_ns.to_le_bytes()),
            OpenUid(uid) => {
                out.push(1);
                out.extend_from_slice(uid);
            }
            Close(handle) | Invalidated(handle) => out.extend(handle.to_le_bytes()),
            Write { generation, handle, data } | Data { generation, handle, data, .. } => {
                out.extend(generation.to_le_bytes());
                out.extend(handle.to_le_bytes());
                if let Data { host_mono_ns, .. } = self.op {
                    out.extend(host_mono_ns.to_le_bytes());
                }
                out.extend_from_slice(data);
            }
            Opened { uid, generation } => {
                out.extend_from_slice(uid);
                out.extend(generation.to_le_bytes());
            }
            Subscribed { handle, size } | Observed { handle, size } | Acquired { handle, size } => {
                out.extend(handle.to_le_bytes());
                out.extend(size.to_le_bytes());
            }
            Counters { device, queue_drop, latest_overwrite, write_failed } => {
                out.extend_from_slice(device);
                out.extend(queue_drop.to_le_bytes());
                out.extend(latest_overwrite.to_le_bytes());
                out.extend(write_failed.to_le_bytes());
            }
            State { generation, online } => {
                out.extend(generation.to_le_bytes());
                out.push(online as u8);
            }
            WriteFailed { generation, request, handle } => {
                out.extend(generation.to_le_bytes());
                out.extend(request.to_le_bytes());
                out.extend(handle.to_le_bytes());
            }
            RxFailed { generation, handle, queued_ns, failed_ns, request, writer } => {
                out.extend(generation.to_le_bytes());
                out.extend(handle.to_le_bytes());
                out.extend(queued_ns.to_le_bytes());
                out.extend(failed_ns.to_le_bytes());
                out.extend(request.to_le_bytes());
                out.extend(writer.to_le_bytes());
            }
            List | SubscribeBytes | AcquireBytes | ListError(_) | ChannelError(_) | CatalogError(_) | SchemaError(_)
            | Closed | Written | Stats | OpenError(_) | SubscribeError(_) | ObserveError(_)
            | AcquireError(_) | CloseError(_) | WriteError(_) | StatsError(_) => {}
        }
        Ok(out)
    }

    /// 半帧留在输入中。帧头错误需断开连接，非法请求体会消费整帧。
    pub fn decode(input: &mut &'a [u8]) -> Result<Option<Self>, Error> {
        use Operation::*;

        let Some((header, rest)) = input.split_first_chunk::<HEADER>() else {
            return Ok(None);
        };
        let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        let op = header[5];
        let status = u16::from_le_bytes([header[6], header[7]]);
        let request = u32::from_le_bytes(header[8..].try_into().unwrap());
        let notification = (DATA..=RX_FAILED).contains(&op);
        if size > MAX_BODY || header[4] != 1 || (request == 0) != notification {
            return Err(Error::Header);
        }
        if notification {
            if status != if matches!(op, WRITE_FAILED | RX_FAILED) { IO } else { 0 } {
                return Err(Error::Header);
            }
        } else if status != 0 {
            if op & 0x80 == 0 || status > 10 || size != 0 {
                return Err(Error::Header);
            }
            let op = failure(op & 0x7f, status)?;
            *input = rest;
            return Ok(Some(Self { request, op }));
        } else if !(LIST..=CATALOG).contains(&(op & 0x7f)) {
            return Err(Error::Header);
        }
        let Some((body, tail)) = rest.split_at_checked(size) else {
            return Ok(None);
        };
        *input = tail;
        let op = match (op, body) {
            (LIST, []) => List,
            (LIST, [1]) => ListTransports,
            (CHANNEL, [dir, text @ ..]) => Channel { dir: direction(*dir)?, name: name(text)? },
            (CATALOG, [dir, a, b]) => Catalog { dir: direction(*dir)?, id: u16::from_le_bytes([*a, *b]) },
            (SCHEMA, [dir, text @ .., a, b]) => Schema {
                dir: direction(*dir)?, name: name(text)?, index: u16::from_le_bytes([*a, *b]),
            },
            (LIST_ACK, bytes) => {
                parse_list(bytes, |_| {})?;
                Listed(bytes)
            }
            (CHANNEL_ACK, bytes) if bytes.len() == 8 => {
                let generation = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                let (id, size) = channel_info(&bytes[4..])?;
                ChannelInfo { generation, id, size }
            }
            (CATALOG_ACK, [dir, bytes @ ..]) if bytes.len() >= 4 => {
                let (id, size) = channel_info(&bytes[..4])?;
                Entry { dir: direction(*dir)?, id, size, name: name(&bytes[4..])? }
            }
            (SCHEMA_ACK, bytes) => {
                field_body(bytes)?;
                Field(bytes)
            }
            (OPEN, [0, text @ ..]) => OpenName(name(text)?),
            (OPEN, [1, uid @ ..]) => OpenUid(uid.try_into().map_err(|_| Error::Body)?),
            (SUBSCRIBE, []) => SubscribeBytes,
            (ACQUIRE, []) => AcquireBytes,
            (OBSERVE, [text @ .., 2]) => RecordRx(name(text)?),
            (SUBSCRIBE | OBSERVE, [text @ .., mode]) => {
                let name = name(text)?;
                let mode = match mode {
                    0 => Mode::Queue,
                    1 => Mode::Latest,
                    _ => return Err(Error::Body),
                };
                if op == SUBSCRIBE { Subscribe { name, mode } } else { Observe { name, mode } }
            }
            (ACQUIRE, text) => Acquire(name(text)?),
            (CLOSE, bytes) => Close(u32::from_le_bytes(bytes.try_into().map_err(|_| Error::Body)?)),
            (STATS, []) => Stats,
            (STATS, bytes) if bytes.len() == 8 => StatsAfter(u64::from_le_bytes(bytes.try_into().unwrap())),
            (WRITE, bytes) if bytes.len() > 8 => Write {
                generation: u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                handle: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                data: &bytes[8..],
            },
            (OPEN_ACK, bytes) if bytes.len() == 16 => Opened {
                uid: bytes[..12].try_into().unwrap(),
                generation: u32::from_le_bytes(bytes[12..].try_into().unwrap()),
            },
            (SUBSCRIBE_ACK | OBSERVE_ACK | ACQUIRE_ACK, bytes) if bytes.len() == 6 => {
                let handle = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                let size = u16::from_le_bytes(bytes[4..].try_into().unwrap());
                match op {
                    SUBSCRIBE_ACK => Subscribed { handle, size },
                    OBSERVE_ACK => Observed { handle, size },
                    _ => Acquired { handle, size },
                }
            }
            (CLOSE_ACK, []) => Closed,
            (WRITE_ACK, []) => Written,
            (STATS_ACK, bytes) if bytes.len() == 56 => Counters {
                device: bytes[..32].try_into().unwrap(),
                queue_drop: u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
                latest_overwrite: u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
                write_failed: u64::from_le_bytes(bytes[48..].try_into().unwrap()),
            },
            (DATA, bytes) if bytes.len() > 16 => Data {
                generation: u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                handle: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                host_mono_ns: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                data: &bytes[16..],
            },
            (STATE, [a, b, c, d, online @ 0..=1]) => State {
                generation: u32::from_le_bytes([*a, *b, *c, *d]),
                online: *online != 0,
            },
            (INVALIDATED, bytes) => Invalidated(u32::from_le_bytes(bytes.try_into().map_err(|_| Error::Body)?)),
            (WRITE_FAILED, bytes) if bytes.len() == 12 => WriteFailed {
                generation: u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                request: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                handle: u32::from_le_bytes(bytes[8..].try_into().unwrap()),
            },
            (RX_FAILED, bytes) if bytes.len() == 32 => RxFailed {
                generation: u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                handle: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                queued_ns: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                failed_ns: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
                request: u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
                writer: u32::from_le_bytes(bytes[28..].try_into().unwrap()),
            },
            _ => return Err(Error::Body),
        };
        Ok(Some(Self { request, op }))
    }
}
