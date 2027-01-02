use super::{Error, Management, Message};
use crate::valid_name;

const HELLO: u8 = 1;
const CHANNELS: u8 = 2;
const SCHEMA: u8 = 3;
const SUBSCRIBE: u8 = 4;
const UNSUBSCRIBE: u8 = 5;
const STATS: u8 = 6;
const BENCH: u8 = 7;
const RAW: u8 = 8;
const NO_SCHEMA: u8 = 4;

pub const RAW_ID: u16 = u16::MAX - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Raw {
    Stop = 0,
    Listen = 1,
    Write = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Tx = 0,
    Rx = 1,
}

#[derive(Debug)]
pub struct Channel {
    pub id: u16,
    pub size: u16,
    pub name: String,
}

#[derive(Debug)]
pub struct Board {
    pub name: String,
    pub uid: [u8; 12],
    pub max_payload: u16,
    pub tx: Vec<Channel>,
    pub rx: Vec<Channel>,
}

/// 设备列表按三个 32 位字显示 UID，板端逐字使用小端序。
pub fn format_uid(bytes: &[u8; 12]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(24);
    for word in bytes.chunks_exact(4) {
        write!(text, "{:08X}", u32::from_le_bytes(word.try_into().unwrap())).unwrap();
    }
    text
}

pub fn parse_uid(hex: &str) -> Option<[u8; 12]> {
    if hex.len() != 24 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut uid = [0; 12];
    for (i, word) in uid.chunks_exact_mut(4).enumerate() {
        let n = u32::from_str_radix(&hex[i * 8..][..8], 16).ok()?;
        word.copy_from_slice(&n.to_le_bytes());
    }
    Some(uid)
}

impl Board {
    pub fn raw_available(&self) -> bool {
        self.tx.len() < RAW_ID as usize && self.rx.len() < RAW_ID as usize
    }

    pub fn channels(&self, dir: Direction) -> &[Channel] {
        match dir {
            Direction::Tx => &self.tx,
            Direction::Rx => &self.rx,
        }
    }

    pub fn channel(&self, dir: Direction, name: &str, size: u16) -> Option<&Channel> {
        self.channels(dir).iter().find(|ch| ch.name == name && ch.size == size)
    }

    fn append(&mut self, dir: Direction, id: u16, body: &[u8]) -> Result<(), Error> {
        let (info, text) = body.split_first_chunk::<5>().ok_or(Error::Management)?;
        let size = u16::from_le_bytes([info[3], info[4]]);
        if info[0] != dir as u8 || info[1..3] != id.to_le_bytes() || !(1..=self.max_payload).contains(&size) {
            return Err(Error::Management);
        }
        let name = name(text)?;
        let entries = match dir {
            Direction::Tx => &mut self.tx,
            Direction::Rx => &mut self.rx,
        };
        if id as usize != entries.len() + 1 || entries.iter().any(|c| c.name == name) {
            return Err(Error::Management);
        }
        entries.push(Channel { id, size, name });
        Ok(())
    }
}

#[derive(Debug)]
pub enum Progress<T = Board> {
    Ignored,
    Next,
    Ready(T),
}

pub struct Discovery {
    nonce: u32,
    limit: usize,
    rid: u16,
    tx_count: u16,
    rx_count: u16,
    board: Option<Board>,
}

fn name(bytes: &[u8]) -> Result<String, Error> {
    let Some((&len, text)) = bytes.split_first() else {
        return Err(Error::Management);
    };
    let text = str::from_utf8(text).map_err(|_| Error::Management)?;
    if len as usize != text.len() || !valid_name(text) {
        return Err(Error::Management);
    }
    Ok(text.to_owned())
}

fn response(msg: Message<'_>, op: u8, rid: u16) -> Result<Option<Management<'_>>, Error> {
    if msg.id != 0 {
        return Ok(None);
    }
    let ack = Management::decode(msg.payload)?;
    Ok((ack.rid == rid && ack.op == (op | 0x80)).then_some(ack))
}

// 目录就绪后，匹配的回复即使有错也结束当前请求。
fn reply_body<'m>(msg: Message<'m>, op: u8, rid: &mut u16) -> Result<Option<&'m [u8]>, Error> {
    let Some(ack) = response(msg, op, *rid)? else {
        return Ok(None);
    };
    *rid = rid.wrapping_add(1).max(1);
    if ack.status != 0 {
        return Err(Error::Status(ack.status));
    }
    Ok(Some(ack.body))
}

impl Discovery {
    pub fn fresh(limit: usize) -> std::io::Result<Self> {
        let mut nonce = [0u8; 4];
        #[cfg(unix)]
        {
            use std::io::Read;
            std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        }
        #[cfg(windows)]
        {
            #[link(name = "bcrypt")]
            unsafe extern "system" {
                fn BCryptGenRandom(algorithm: usize, buf: *mut u8, len: u32, flags: u32) -> i32;
            }
            // BCRYPT_USE_SYSTEM_PREFERRED_RNG
            if unsafe { BCryptGenRandom(0, nonce.as_mut_ptr(), 4, 2) } < 0 {
                return Err(std::io::Error::other("BCryptGenRandom failed"));
            }
        }
        Ok(Self::new(u32::from_le_bytes(nonce), limit))
    }

    pub fn new(nonce: u32, limit: usize) -> Self {
        Self { nonce, limit, rid: 1, tx_count: 0, rx_count: 0, board: None }
    }

    fn channel(&self) -> Option<(Direction, u16)> {
        let board = self.board.as_ref()?;
        if board.tx.len() < self.tx_count as usize {
            Some((Direction::Tx, board.tx.len() as u16 + 1))
        } else if board.rx.len() < self.rx_count as usize {
            Some((Direction::Rx, board.rx.len() as u16 + 1))
        } else {
            None
        }
    }

    /// 返回 ID 0 的请求载荷。收到匹配回复前，重复调用保留原请求号。
    pub fn request(&self) -> Result<Vec<u8>, Error> {
        if let Some((dir, id)) = self.channel() {
            return self.channel_request(dir, id);
        }
        let mut body = [0; 6];
        body[0] = 1;
        body[2..].copy_from_slice(&self.nonce.to_le_bytes());
        Management { op: HELLO, status: 0, rid: self.rid, body: &body }.encode()
    }

    pub fn channel_request(&self, dir: Direction, id: u16) -> Result<Vec<u8>, Error> {
        let [lo, hi] = id.to_le_bytes();
        Management { op: CHANNELS, status: 0, rid: self.rid, body: &[dir as u8, lo, hi] }.encode()
    }

    /// 在线追加一个 TX 目录项。NOT_FOUND 表示已经到达当前目录末尾。
    pub fn extend_tx(&mut self, board: &mut Board, id: u16, msg: Message<'_>) -> Result<Progress<()>, Error> {
        match reply_body(msg, CHANNELS, &mut self.rid) {
            Ok(None) => Ok(Progress::Ignored),
            Ok(Some(body)) => {
                board.append(Direction::Tx, id, body)?;
                Ok(Progress::Next)
            }
            Err(Error::Status(3)) => Ok(Progress::Ready(())),
            Err(e) => Err(e),
        }
    }

    /// 只在 Ready 时交出完整目录。每轮握手使用新的 nonce。
    pub fn receive(&mut self, msg: Message<'_>) -> Result<Progress, Error> {
        let channel = self.channel();
        let op = if channel.is_some() { CHANNELS } else { HELLO };
        let Some(ack) = response(msg, op, self.rid)? else {
            return Ok(Progress::Ignored);
        };
        if ack.status != 0 {
            return Err(Error::Status(ack.status));
        }
        if let Some((dir, id)) = channel {
            self.board.as_mut().unwrap().append(dir, id, ack.body)?;
        } else {
            let (info, text) = ack.body.split_first_chunk::<24>().ok_or(Error::Management)?;
            if info[2..6] != self.nonce.to_le_bytes() {
                return Ok(Progress::Ignored);
            }
            let max_payload = u16::from_le_bytes([info[18], info[19]]);
            if info[..2] != [1, 0] || !(128..=self.limit).contains(&(max_payload as usize)) {
                return Err(Error::Management);
            }
            self.board = Some(Board {
                name: name(text)?,
                uid: info[6..18].try_into().unwrap(),
                max_payload,
                tx: Vec::new(),
                rx: Vec::new(),
            });
            self.tx_count = u16::from_le_bytes([info[20], info[21]]);
            self.rx_count = u16::from_le_bytes([info[22], info[23]]);
        }
        self.rid = self.rid.wrapping_add(1).max(1);
        if self.channel().is_some() {
            Ok(Progress::Next)
        } else {
            Ok(Progress::Ready(self.board.take().unwrap()))
        }
    }

    /// 目录就绪后，按需查询一个通道。沿用本次握手的请求号序列。
    pub fn schema<'a>(&'a mut self, dir: Direction, channel: &'a Channel) -> Schema<'a> {
        Schema { rid: &mut self.rid, dir, channel, table: Fields::default() }
    }

    pub fn field_request(&self, key: FieldKey) -> Result<Vec<u8>, Error> {
        key.request(self.rid)
    }

    /// IPC 转发单个字段的原始响应体，收集整张表的一端再校验字段之间的关系。
    pub fn field_reply<'m>(
        &mut self, key: FieldKey, size: u16, msg: Message<'m>,
    ) -> Result<Option<&'m [u8]>, Error> {
        let Some(body) = reply_body(msg, SCHEMA, &mut self.rid)? else { return Ok(None) };
        key.decode(body, size)?;
        Ok(Some(body))
    }

    /// 使用本轮目录中的 TX 通道。收到确认前重试同一请求。
    pub fn subscription(&mut self, tx: &Channel, enabled: bool) -> Subscription<'_> {
        let op = if enabled { SUBSCRIBE } else { UNSUBSCRIBE };
        Subscription { rid: &mut self.rid, op, value: tx.id }
    }

    /// 0 停止，1..=32 请求设备发送一批，65535 开启设备接收。
    pub fn bench(&mut self, count: u16) -> EchoQuery<'_> {
        EchoQuery { rid: &mut self.rid, op: BENCH, value: count }
    }

    pub fn raw(&mut self, action: Raw) -> EchoQuery<'_> {
        EchoQuery { rid: &mut self.rid, op: RAW, value: action as u16 }
    }

    pub fn stats(&mut self) -> StatsQuery<'_> {
        StatsQuery { rid: &mut self.rid }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FieldType {
    U8 = 1, I8, U16, I16, U32, I32, U64, I64, F32, F64,
}

#[derive(Debug)]
pub struct Field {
    pub name: String,
    pub kind: FieldType,
    pub offset: u16,
    pub count: u16,
}

impl Field {
    fn end(&self) -> usize {
        use FieldType::*;
        let width = match self.kind {
            U8 | I8 => 1,
            U16 | I16 => 2,
            U32 | I32 | F32 => 4,
            U64 | I64 | F64 => 8,
        };
        self.offset as usize + self.count as usize * width
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldKey {
    pub dir: Direction,
    pub id: u16,
    pub index: u16,
}

impl FieldKey {
    fn bytes(self) -> [u8; 5] {
        let [a, b] = self.id.to_le_bytes();
        let [c, d] = self.index.to_le_bytes();
        [self.dir as u8, a, b, c, d]
    }

    fn request(self, rid: u16) -> Result<Vec<u8>, Error> {
        Management { op: SCHEMA, status: 0, rid, body: &self.bytes() }.encode()
    }

    fn decode(self, body: &[u8], size: u16) -> Result<(u16, Field), Error> {
        use FieldType::*;
        let (info, text) = body.split_first_chunk::<12>().ok_or(Error::Management)?;
        let total = u16::from_le_bytes([info[5], info[6]]);
        if info[..5] != self.bytes() || self.index >= total || total > 255 {
            return Err(Error::Management);
        }
        let kind = match info[7] {
            1 => U8,
            2 => I8,
            3 => U16,
            4 => I16,
            5 => U32,
            6 => I32,
            7 => U64,
            8 => I64,
            9 => F32,
            10 => F64,
            _ => return Err(Error::Management),
        };
        let field = Field {
            name: name(text)?,
            kind,
            offset: u16::from_le_bytes([info[8], info[9]]),
            count: u16::from_le_bytes([info[10], info[11]]),
        };
        if field.count == 0 || field.end() > size as usize {
            return Err(Error::Management);
        }
        Ok((total, field))
    }
}

#[derive(Default)]
pub struct Fields {
    total: u16,
    fields: Vec<Field>,
}

impl Fields {
    fn key(&self, dir: Direction, channel: &Channel) -> FieldKey {
        FieldKey { dir, id: channel.id, index: self.fields.len() as u16 }
    }

    pub fn push(
        &mut self, dir: Direction, channel: &Channel, body: &[u8],
    ) -> Result<Progress<Vec<Field>>, Error> {
        let (total, field) = self.key(dir, channel).decode(body, channel.size)?;
        if self.total != 0 && self.total != total {
            return Err(Error::Management);
        }
        let end = field.end();
        for prev in &self.fields {
            if prev.name == field.name
                || (usize::from(prev.offset) < end && usize::from(field.offset) < prev.end())
            {
                return Err(Error::Management);
            }
        }
        self.total = total;
        self.fields.push(field);
        if self.fields.len() == total as usize {
            Ok(Progress::Ready(std::mem::take(&mut self.fields)))
        } else {
            Ok(Progress::Next)
        }
    }
}

pub struct Schema<'a> {
    rid: &'a mut u16,
    dir: Direction,
    channel: &'a Channel,
    table: Fields,
}

impl Schema<'_> {
    pub fn request(&self) -> Result<Vec<u8>, Error> {
        self.table.key(self.dir, self.channel).request(*self.rid)
    }

    /// 收齐并校验通过后才交出字段。空表表示设备返回 NO_SCHEMA，出错时结束本次查询。
    pub fn receive(&mut self, msg: Message<'_>) -> Result<Progress<Vec<Field>>, Error> {
        match reply_body(msg, SCHEMA, self.rid) {
            Ok(Some(body)) => self.table.push(self.dir, self.channel, body),
            Ok(None) => Ok(Progress::Ignored),
            Err(Error::Status(NO_SCHEMA)) if self.table.fields.is_empty() => {
                Ok(Progress::Ready(Vec::new()))
            }
            Err(e) => Err(e),
        }
    }
}

pub type Subscription<'a> = EchoQuery<'a>;

/// 回复原样带回一个 u16，订阅时为通道 ID，测速时为帧数。
pub struct EchoQuery<'a> {
    rid: &'a mut u16,
    op: u8,
    value: u16,
}

impl EchoQuery<'_> {
    pub fn request(&self) -> Result<Vec<u8>, Error> {
        let body = self.value.to_le_bytes();
        Management { op: self.op, status: 0, rid: *self.rid, body: &body }.encode()
    }

    pub fn receive(&mut self, msg: Message<'_>) -> Result<Progress<()>, Error> {
        let Some(body) = reply_body(msg, self.op, self.rid)? else {
            return Ok(Progress::Ignored);
        };
        if body != self.value.to_le_bytes() {
            return Err(Error::Management);
        }
        Ok(Progress::Ready(()))
    }
}

#[derive(Debug)]
pub struct Stats {
    pub tx_accepted: u32,
    pub tx_bytes: u32,
    pub tx_rejected: u32,
    pub tx_overwritten: u32,
    pub rx_accepted: u32,
    pub rx_bytes: u32,
    pub rx_invalid: u32,
    pub sessions: u32,
}

pub struct StatsQuery<'a> {
    rid: &'a mut u16,
}

impl StatsQuery<'_> {
    pub fn request(&self) -> Result<Vec<u8>, Error> {
        Management { op: STATS, status: 0, rid: *self.rid, body: &[] }.encode()
    }

    pub fn receive(&mut self, msg: Message<'_>) -> Result<Progress<Stats>, Error> {
        let Some(body) = reply_body(msg, STATS, self.rid)? else {
            return Ok(Progress::Ignored);
        };
        Stats::decode(body).map(Progress::Ready)
    }
}

impl Stats {
    pub(crate) fn decode(body: &[u8]) -> Result<Self, Error> {
        let ([tx, tx_bytes, rejected, overwritten, rx, rx_bytes, invalid, sessions], []) =
            body.as_chunks::<4>()
        else {
            return Err(Error::Management);
        };
        Ok(Self {
            tx_accepted: u32::from_le_bytes(*tx),
            tx_bytes: u32::from_le_bytes(*tx_bytes),
            tx_rejected: u32::from_le_bytes(*rejected),
            tx_overwritten: u32::from_le_bytes(*overwritten),
            rx_accepted: u32::from_le_bytes(*rx),
            rx_bytes: u32::from_le_bytes(*rx_bytes),
            rx_invalid: u32::from_le_bytes(*invalid),
            sessions: u32::from_le_bytes(*sessions),
        })
    }
}

#[test]
fn tx_can_appear_after_the_end_of_the_directory() {
    let mut scan = Discovery::new(0, 480);
    let mut board = Board {
        name: "board".into(), uid: [0; 12], max_payload: 480,
        tx: vec![Channel { id: 1, size: 8, name: "info".into() }], rx: vec![],
    };
    let end = Message { id: 0, payload: &[0x82, 3, 1, 0] };
    assert!(matches!(scan.extend_tx(&mut board, 2, end), Ok(Progress::Ready(()))));
    assert_eq!(scan.channel_request(Direction::Tx, 2).unwrap(), [2, 0, 2, 0, 0, 2, 0]);
    assert!(matches!(scan.extend_tx(&mut board, 2, end), Ok(Progress::Ignored)));
    let new = Message { id: 0, payload: &[0x82, 0, 2, 0, 0, 2, 0, 4, 0, 2, b'r', b'c'] };
    assert!(matches!(scan.extend_tx(&mut board, 2, new), Ok(Progress::Next)));
    assert_eq!(board.channel(Direction::Tx, "info", 8).unwrap().id, 1);
    assert_eq!(board.channel(Direction::Tx, "rc", 4).unwrap().id, 2);
    let duplicate = Message { id: 0, payload: &[0x82, 0, 3, 0, 0, 3, 0, 4, 0, 2, b'r', b'c'] };
    assert!(matches!(scan.extend_tx(&mut board, 3, duplicate), Err(Error::Management)));
    assert_eq!(board.tx.len(), 2);
}

#[test]
fn bench_requires_matching_request_and_count() {
    let mut scan = Discovery::new(0, 480);
    let mut query = scan.bench(32);
    assert_eq!(query.request().unwrap(), [7, 0, 1, 0, 32, 0]);
    let reply = |payload| Message { id: 0, payload };
    assert!(matches!(query.receive(reply(&[0x87, 0, 2, 0, 32, 0])), Ok(Progress::Ignored)));
    assert!(matches!(query.receive(reply(&[0x87, 0, 1, 0, 32, 0])), Ok(Progress::Ready(()))));
    let mut upload = scan.bench(u16::MAX);
    assert!(matches!(upload.receive(reply(&[0x87, 0, 2, 0, 32, 0])), Err(Error::Management)));
    assert!(matches!(scan.bench(u16::MAX).receive(reply(&[0x87, 7, 3, 0])), Err(Error::Status(7))));
}

#[test]
fn invalid_field_consumes_request_id() {
    let drive = Channel { id: 1, size: 20, name: "drive".into() };
    let mut rid = 6;
    let mut query = Schema {
        rid: &mut rid,
        dir: Direction::Tx,
        channel: &drive,
        table: Fields::default(),
    };
    // 类型 11 未定义。下一条查询需要能识别这条回复的迟到副本。
    let ack = Message {
        id: 0,
        payload: &[0x83, 0, 6, 0, 0, 1, 0, 0, 0, 1, 0, 11, 0, 0, 1, 0, 1, b'x'],
    };
    assert!(matches!(query.receive(ack), Err(Error::Management)));
    assert_eq!(rid, 7);
}
