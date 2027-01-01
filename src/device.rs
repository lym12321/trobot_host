pub mod discovery;
pub mod direct;
#[cfg(target_os = "linux")]
pub mod serial;
#[cfg(windows)]
#[path = "device/windows.rs"]
pub mod serial;
#[cfg(any(target_os = "linux", feature = "usb"))]
pub mod usb;

const HEADER: usize = 4;
const MANAGEMENT_HEADER: usize = 4;
pub const USB_LIMIT: usize = 2044;
pub const SERIAL_LIMIT: usize = 480;

#[derive(Clone, Copy, Default)]
pub enum Baud {
    #[default]
    B115200,
    B2000000,
}

impl Baud {
    fn rate(self) -> u32 {
        match self {
            Self::B115200 => 115200,
            Self::B2000000 => 2000000,
        }
    }
}

impl std::str::FromStr for Baud {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "115200" => Ok(Self::B115200),
            "2000000" => Ok(Self::B2000000),
            _ => Err("expected --baud 115200 or 2000000"),
        }
    }
}

const fn segment_size(payload: usize) -> usize {
    let raw = HEADER + payload + 2;
    raw + raw / 254 + 1
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Length,
    Cobs,
    Crc,
    Management,
    Status(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message<'a> {
    pub id: u16,
    pub payload: &'a [u8],
}

impl<'a> Message<'a> {
    fn header(self, limit: usize) -> Result<[u8; HEADER], Error> {
        if !(1..=limit).contains(&self.payload.len()) {
            return Err(Error::Length);
        }
        let [a, b] = self.id.to_le_bytes();
        let [c, d] = (self.payload.len() as u16).to_le_bytes();
        Ok([a, b, c, d])
    }

    pub fn encode(self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.append_usb(&mut out)?;
        Ok(out)
    }

    fn append_usb(self, out: &mut Vec<u8>) -> Result<(), Error> {
        let header = self.header(USB_LIMIT)?;
        out.reserve(HEADER + self.payload.len());
        out.extend(header);
        out.extend_from_slice(self.payload);
        Ok(())
    }

    fn parse_header([a, b, c, d]: [u8; HEADER], limit: usize) -> Result<(u16, usize), Error> {
        let size = u16::from_le_bytes([c, d]) as usize;
        if !(1..=limit).contains(&size) {
            return Err(Error::Length);
        }
        Ok((u16::from_le_bytes([a, b]), size))
    }

    /// 只消费完整消息。半帧留在输入中，长度错误需要重置流。
    pub fn decode(input: &mut &'a [u8]) -> Result<Option<Self>, Error> {
        let Some((header, rest)) = input.split_first_chunk::<HEADER>() else {
            return Ok(None);
        };
        let (id, size) = Self::parse_header(*header, USB_LIMIT)?;
        let Some((payload, tail)) = rest.split_at_checked(size) else {
            return Ok(None);
        };
        *input = tail;
        Ok(Some(Self { id, payload }))
    }

    pub fn encode_serial(self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.append_serial(&mut out)?;
        Ok(out)
    }

    fn append_serial(self, out: &mut Vec<u8>) -> Result<(), Error> {
        let header = self.header(SERIAL_LIMIT)?;
        let bytes = header.into_iter().chain(self.payload.iter().copied());
        let crc = crc16(bytes.clone()).to_le_bytes();
        out.reserve(segment_size(self.payload.len()) + 1);
        let mut code = out.len();
        out.push(0);
        for byte in bytes.chain(crc) {
            if byte != 0 {
                out.push(byte);
            }
            if byte == 0 || out.len() - code == 255 {
                out[code] = (out.len() - code) as u8;
                code = out.len();
                out.push(0);
            }
        }
        out[code] = (out.len() - code) as u8;
        out.push(0);
        Ok(())
    }
}

pub fn crc16(bytes: impl Iterator<Item = u8>) -> u16 {
    let mut crc = 0xffff;
    for byte in bytes {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0x8408
            };
        }
    }
    crc
}

pub enum Codec {
    Serial(SerialRx),
    #[cfg(any(target_os = "linux", feature = "usb"))]
    Usb(usb::Rx),
}

impl Codec {
    pub fn encode(&self, msg: Message<'_>) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.append(&mut out, msg)?;
        Ok(out)
    }

    fn append(&self, out: &mut Vec<u8>, msg: Message<'_>) -> Result<(), Error> {
        match self {
            Self::Serial(_) => msg.append_serial(out),
            #[cfg(any(target_os = "linux", feature = "usb"))]
            Self::Usb(_) => msg.append_usb(out),
        }
    }

    #[cfg(any(target_os = "linux", feature = "usb"))]
    pub fn configure(&mut self, board: &discovery::Board) {
        if let Self::Usb(rx) = self {
            rx.configure(board);
        }
    }

    pub fn next(&mut self, input: &mut &[u8]) -> Result<Option<Message<'_>>, Error> {
        match self {
            // 串口错误只丢弃当前段，USB 失步则终止整条流。
            Self::Serial(rx) => Ok(rx.next(input).unwrap_or(None)),
            #[cfg(any(target_os = "linux", feature = "usb"))]
            Self::Usb(rx) => rx.next(input),
        }
    }
}

pub struct SerialRx {
    buf: [u8; segment_size(SERIAL_LIMIT)],
    used: usize,
}

impl Default for SerialRx {
    fn default() -> Self {
        Self {
            buf: [0; segment_size(SERIAL_LIMIT)],
            used: 0,
        }
    }
}

impl SerialRx {
    /// 错误只消费到当前分隔符。继续传入剩余字节即可读取下一帧。
    pub fn next(&mut self, input: &mut &[u8]) -> Result<Option<Message<'_>>, Error> {
        while let Some((&byte, rest)) = input.split_first() {
            *input = rest;
            if byte != 0 {
                if self.used < self.buf.len() {
                    self.buf[self.used] = byte;
                    self.used += 1;
                } else {
                    self.used = self.buf.len() + 1;
                }
                continue;
            }
            if self.used != 0 {
                let size = std::mem::take(&mut self.used);
                let frame = self.buf.get_mut(..size).ok_or(Error::Length)?;
                return decode_segment(frame).map(Some);
            }
        }
        Ok(None)
    }
}

fn decode_segment(frame: &mut [u8]) -> Result<Message<'_>, Error> {
    let (mut read, mut written) = (0, 0);
    while read < frame.len() {
        let code = frame[read] as usize;
        let end = read + code;
        if end > frame.len() {
            return Err(Error::Cobs);
        }
        frame.copy_within(read + 1..end, written);
        written += code - 1;
        read = end;
        if code != 255 && read < frame.len() {
            frame[written] = 0;
            written += 1;
        }
    }
    let (mut data, crc) = frame[..written].split_last_chunk::<2>().ok_or(Error::Length)?;
    if !(HEADER + 1..=HEADER + SERIAL_LIMIT).contains(&data.len()) {
        return Err(Error::Length);
    }
    if crc16(data.iter().copied()) != u16::from_le_bytes(*crc) {
        return Err(Error::Crc);
    }
    let msg = Message::decode(&mut data)?.ok_or(Error::Length)?;
    if !data.is_empty() {
        return Err(Error::Length);
    }
    Ok(msg)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Management<'a> {
    /// 请求的最高位为 0，响应的最高位为 1。
    pub op: u8,
    pub status: u8,
    pub rid: u16,
    pub body: &'a [u8],
}

impl<'a> Management<'a> {
    fn check(self) -> Result<(), Error> {
        if self.op & 0x7f == 0 || self.rid == 0 {
            return Err(Error::Management);
        }
        if self.status != 0 && (self.op & 0x80 == 0 || self.status > 7 || !self.body.is_empty()) {
            return Err(Error::Management);
        }
        if self.body.len() > USB_LIMIT - MANAGEMENT_HEADER {
            return Err(Error::Length);
        }
        Ok(())
    }

    /// 生成 ID 为 0 的设备消息所用的载荷。
    pub fn encode(self) -> Result<Vec<u8>, Error> {
        self.check()?;
        let mut payload = Vec::with_capacity(MANAGEMENT_HEADER + self.body.len());
        payload.extend([self.op, self.status]);
        payload.extend(self.rid.to_le_bytes());
        payload.extend_from_slice(self.body);
        Ok(payload)
    }

    pub fn decode(payload: &'a [u8]) -> Result<Self, Error> {
        let (header, body) = payload
            .split_first_chunk::<MANAGEMENT_HEADER>()
            .ok_or(Error::Management)?;
        let msg = Self {
            op: header[0],
            status: header[1],
            rid: u16::from_le_bytes([header[2], header[3]]),
            body,
        };
        msg.check()?;
        Ok(msg)
    }
}
