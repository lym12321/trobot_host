use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::{Duration, Instant};
use super::discovery::{Board, Channel, Direction, Discovery, Field, Progress, Stats};
use super::{Baud, Codec, Error, Message, SerialRx, serial};
#[cfg(any(target_os = "linux", feature = "usb"))]
use super::{USB_LIMIT, usb};

pub type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

enum Link {
    Serial(File),
    #[cfg(any(target_os = "linux", feature = "usb"))]
    Usb(usb::Port),
}

impl Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Serial(file) => {
                let n = file.read(buf)?;
                // Linux 的 VTIME 到期和挂断都可能读到 0 字节，挂断后 TCGETS 返回 EIO。
                #[cfg(target_os = "linux")]
                if n == 0 {
                    serial::settings(file)?;
                }
                Ok(n)
            }
            #[cfg(any(target_os = "linux", feature = "usb"))]
            Self::Usb(port) => {
                let buf: &mut [u8; 4096] = buf.try_into().map_err(|_| io::ErrorKind::InvalidInput)?;
                let start = Instant::now();
                while let Some(left) = Duration::from_millis(500).checked_sub(start.elapsed()) {
                    let n = port.receive(buf, left.as_millis().max(1) as u32)?;
                    if n != 0 {
                        return Ok(n);
                    }
                }
                Ok(0)
            }
        }
    }
}

pub struct Port {
    io: BufReader<Link>,
    rx: Codec,
    consumed: u64,
}

impl Port {
    /// 串口优先用板载 UART 的 2 Mbaud。驱动拒绝该速率或 HELLO 超时时，再用 115200。
    pub fn open(path: &str) -> Result<(Self, Discovery, Board)> {
        Self::connect(path, None)
    }

    pub fn open_at(path: &str, baud: Baud) -> Result<(Self, Discovery, Board)> {
        Self::connect(path, Some(baud))
    }

    fn connect(path: &str, baud: Option<Baud>) -> Result<(Self, Discovery, Board)> {
        if path == "--usb" {
            #[cfg(not(any(target_os = "linux", feature = "usb")))]
            return Err("build with --features usb to use --usb".into());
            #[cfg(any(target_os = "linux", feature = "usb"))]
            {
                let io = BufReader::with_capacity(4096, Link::Usb(usb::Port::open()?));
                let port = Self { io, rx: Codec::Usb(usb::Rx::default()), consumed: 0 };
                return port.discover(Discovery::fresh(USB_LIMIT)?)?.ok_or_else(|| "USB HELLO timed out".into());
            }
        }

        let rates = baud.as_ref().map(std::slice::from_ref).unwrap_or(&[Baud::B2000000, Baud::B115200]);
        for (i, &rate) in rates.iter().enumerate() {
            let (mut file, scan) = match serial::open_at(path, rate) {
                Err(e) if e.kind() == io::ErrorKind::InvalidInput && i + 1 < rates.len() => continue,
                result => result?,
            };
            file.write_all(&[0])?;
            let io = BufReader::with_capacity(512, Link::Serial(file));
            let port = Self { io, rx: Codec::Serial(SerialRx::default()), consumed: 0 };
            if let Some(device) = port.discover(scan)? {
                return Ok(device);
            }
        }
        let rates = rates.iter().map(|b| b.rate().to_string()).collect::<Vec<_>>().join(" and ");
        Err(format!("{path}: HELLO timed out at {rates} baud").into())
    }

    fn discover(mut self, mut scan: Discovery) -> Result<Option<(Self, Discovery, Board)>> {
        let hello = scan.request().map_err(|e| format!("request: {e:?}"))?;
        self.send(Message { id: 0, payload: &hello })?;
        let board = match self.wait(|msg| scan.receive(msg))? {
            Progress::Ignored => return Ok(None),
            Progress::Ready(board) => board,
            Progress::Next => loop {
                if let Some(board) = self.query("channel directory", scan.request(), 2, |msg| scan.receive(msg))? {
                    break board;
                }
            },
        };
        #[cfg(any(target_os = "linux", feature = "usb"))]
        self.rx.configure(&board);
        Ok(Some((self, scan, board)))
    }

    pub fn schema(&mut self, scan: &mut Discovery, dir: Direction, ch: &Channel) -> Result<Vec<Field>> {
        let mut query = scan.schema(dir, ch);
        loop {
            if let Some(fields) = self.query("schema", query.request(), 2, |msg| query.receive(msg))? {
                return Ok(fields);
            }
        }
    }

    pub fn stats(&mut self, scan: &mut Discovery) -> Result<Stats> {
        let mut query = scan.stats();
        self.query("stats", query.request(), 2, |msg| query.receive(msg))?
            .ok_or_else(|| "missing counters".into())
    }

    pub fn send(&mut self, msg: Message<'_>) -> Result<()> {
        self.send_batch([msg])
    }

    /// 一批最多 32 KiB Bulk 数据，或 115200 8N1 下约 680 ms 的串口数据。
    pub const MAX_BATCH: usize = 16;

    /// 最多 MAX_BATCH 条，整批编码通过后按序写入。传输失败时可能已有部分消息到达设备。
    pub fn send_batch<'a>(&mut self, messages: impl IntoIterator<Item = Message<'a>>) -> Result<()> {
        let mut bytes = Vec::new();
        for (i, msg) in messages.into_iter().enumerate() {
            if i == Self::MAX_BATCH {
                return Err("too many messages in batch".into());
            }
            self.rx.append(&mut bytes, msg).map_err(|e| format!("request: {e:?}"))?;
        }
        if bytes.is_empty() {
            return Ok(());
        }
        match self.io.get_mut() {
            Link::Serial(file) => {
                // 115200 8N1 发送 4 KiB 约需 356 ms，给 Windows 500 ms 写超时留余量。
                for chunk in bytes.chunks(4096) {
                    file.write_all(chunk)?;
                }
            }
            #[cfg(any(target_os = "linux", feature = "usb"))]
            Link::Usb(port) => port.send(&bytes)?,
        }
        Ok(())
    }

    /// 解码器已消费的输入字节，含坏帧，不含预读但尚未解析的部分。
    pub fn consumed_bytes(&self) -> u64 {
        self.consumed
    }

    // ACK 后紧跟的业务数据留给下一次读取。
    pub fn wait<T>(
        &mut self,
        mut receive: impl FnMut(Message<'_>) -> Result<Progress<T>, Error>,
    ) -> Result<Progress<T>> {
        let start = Instant::now();
        loop {
            let mut input = self.io.fill_buf()?;
            if input.is_empty() || start.elapsed() >= Duration::from_millis(500) {
                return Ok(Progress::Ignored);
            }
            let len = input.len();
            let frame = self.rx.next(&mut input).map_err(|e| format!("stream: {e:?}"))?;
            let consumed = len - input.len();
            self.io.consume(consumed);
            self.consumed += consumed as u64;
            if let Some(msg) = frame {
                match receive(msg).map_err(|e| format!("response: {e:?}"))? {
                    Progress::Ignored => {}
                    progress => return Ok(progress),
                }
            }
        }
    }

    pub fn query<T>(
        &mut self,
        operation: &str,
        request: Result<Vec<u8>, Error>,
        mut retries: u8,
        mut receive: impl FnMut(Message<'_>) -> Result<Progress<T>, Error>,
    ) -> Result<Option<T>> {
        let payload = request.map_err(|e| format!("request: {e:?}"))?;
        loop {
            self.send(Message { id: 0, payload: &payload })?;
            match self.wait(&mut receive)? {
                Progress::Ignored if retries == 0 => return Err(format!("{operation} timed out").into()),
                Progress::Ignored => retries -= 1,
                Progress::Next => return Ok(None),
                Progress::Ready(result) => return Ok(Some(result)),
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn serial_batch_checks_all_frames_before_writing() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use super::SERIAL_LIMIT;

    let (mut peer, client) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut port = Port {
        io: BufReader::new(Link::Serial(File::from(OwnedFd::from(client)))),
        rx: Codec::Serial(SerialRx::default()),
        consumed: 0,
    };
    let first = Message { id: 1, payload: &[0, 2, 0] };
    let full = Message { id: 2, payload: &[0x55; SERIAL_LIMIT] };
    let invalid = Message { id: 3, payload: &[] };
    assert!(port.send_batch([first, invalid]).is_err());
    assert!(port.send_batch([first; Port::MAX_BATCH + 1]).is_err());

    let batch = [full, first, full, full, full, full, full, full, full, full];
    port.send_batch(batch).unwrap();
    drop(port);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).unwrap();
    let mut input = bytes.as_slice();
    let mut rx = SerialRx::default();
    for msg in batch {
        assert_eq!(rx.next(&mut input), Ok(Some(msg)));
    }
    assert!(input.is_empty());
}

#[cfg(unix)]
#[test]
fn sample_after_ack_in_one_read() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (mut peer, client) = UnixStream::pair().unwrap();
    let io = BufReader::new(Link::Serial(File::from(OwnedFd::from(client))));
    let mut port = Port { io, rx: Codec::Serial(SerialRx::default()), consumed: 0 };
    let ack = Message { id: 0, payload: &[0x84, 0, 4, 0, 1, 0] };
    let sample = Message { id: 1, payload: &[7; 20] };
    let bytes = [ack.encode_serial().unwrap(), sample.encode_serial().unwrap()].concat();
    peer.write_all(&bytes).unwrap();
    drop(peer);
    assert_eq!(port.io.fill_buf().unwrap(), bytes);
    let mut consumed = 0;
    for expected in [ack, sample] {
        let got = port.wait(|msg| {
            assert_eq!(msg, expected);
            Ok(Progress::Ready(()))
        });
        assert!(matches!(got, Ok(Progress::Ready(()))));
        consumed += expected.encode_serial().unwrap().len() as u64;
        assert_eq!(port.consumed_bytes(), consumed);
    }
}
