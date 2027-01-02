use super::client::{Client, Role};
use super::{BUSY, INVALID, IO, linux};
use super::mount::{Target, verify_cdc};
use super::usb::{Event, Worker};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::time::{Duration, Instant};
use trobot_protocol::device::discovery::{Board, Direction, Discovery, FieldKey, Progress, RAW_ID, Raw};
use trobot_protocol::device::{self, Codec, Message, SerialRx, serial};
use trobot_protocol::ipc::{NOT_FOUND, NO_SCHEMA, Operation::*};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Hello,
    Channels,
    NextTx(u16),
    Change(u16, bool),
    Raw(Raw),
    Schema(FieldKey),
    Stats { through: u64 },
}

struct Pending {
    request: Request,
    bytes: Vec<u8>,
    sent: usize,
    deadline: Instant,
    retries: u8,
}

pub struct Command {
    pub owner: RawFd,
    pub id: u16,
    pub queued_ns: u64,
    pub handle: u32,
    pub request: u32,
    pub bytes: Vec<u8>,
    pub sent: usize,
}

enum Link {
    Serial(File),
    Usb(Worker),
}

pub struct Device {
    link: Link,
    pub codec: Codec,
    pub board: Option<Board>,
    pub online: bool,
    pub commands: VecDeque<Command>,
    pub last_queued_ns: u64,
    scan: Discovery,
    confirmed: Vec<bool>,
    raw_tx: bool,
    pending: Option<Pending>,
    heartbeat: Instant,
}

const TIMEOUT: Duration = Duration::from_millis(500);

fn protocol(e: device::Error) -> io::Error {
    io::Error::other(format!("device response: {e:?}"))
}

impl Device {
    pub fn open(target: &Target, baud: device::Baud) -> io::Result<Self> {
        let (file, scan) = match target {
            Target::Bulk(address) => {
                return Ok(Self::new(Link::Usb(Worker::start(*address)?), Codec::Usb(Default::default()),
                                    Discovery::fresh(device::USB_LIMIT)?));
            }
            Target::Serial(path) => serial::open_nonblocking_at(path, baud)?,
            Target::Cdc { path, tty } => serial::open_checked(path, baud, |file| verify_cdc(tty, file))?,
        };
        let mut dev = Self::new(Link::Serial(file), Codec::Serial(SerialRx::default()), scan);
        dev.begin(Request::Hello)?;
        Ok(dev)
    }

    fn new(link: Link, codec: Codec, scan: Discovery) -> Self {
        Self {
            link,
            codec,
            board: None,
            online: false,
            commands: VecDeque::new(),
            last_queued_ns: 0,
            scan,
            confirmed: Vec::new(),
            raw_tx: false,
            pending: None,
            heartbeat: Instant::now(),
        }
    }

    pub fn command_limit(&self) -> usize {
        // 按最大编码帧给写队列预留 64 KiB。
        match self.link {
            Link::Serial(_) => 65536 / 512,
            Link::Usb(_) => 65536 / 2048,
        }
    }

    pub fn cancel(&mut self, owner: RawFd, handle: Option<u32>) {
        // 已进入物理链路的帧必须写完，未开始的写入随句柄撤销。
        self.commands.retain_mut(|p| {
            if p.owner != owner || handle.is_some_and(|h| p.handle != h) {
                return true;
            }
            if handle.is_none() {
                p.owner = -1; // 断开后 fd 可能被新连接复用。
            }
            if p.sent != 0 && let Link::Usb(worker) = &mut self.link && worker.cancel() {
                return false;
            }
            p.sent != 0
        });
    }

    fn begin(&mut self, request: Request) -> io::Result<()> {
        let payload = match request {
            Request::Hello | Request::Channels => self.scan.request(),
            Request::NextTx(id) => self.scan.channel_request(Direction::Tx, id),
            Request::Raw(action) => self.scan.raw(action).request(),
            Request::Change(id, on) => {
                let ch = &self.board.as_ref().unwrap().tx[id as usize - 1];
                self.scan.subscription(ch, on).request()
            }
            Request::Schema(key) => self.scan.field_request(key),
            Request::Stats { .. } => self.scan.stats().request(),
        }.map_err(protocol)?;
        let mut bytes = self.codec.encode(Message { id: 0, payload: &payload }).map_err(protocol)?;
        if request == Request::Hello && matches!(self.link, Link::Serial(_)) {
            bytes.insert(0, 0);
        }
        self.pending = Some(Pending {
            request,
            bytes,
            sent: 0,
            deadline: Instant::now() + TIMEOUT,
            retries: if request == Request::Hello { 0 } else { 2 },
        });
        Ok(())
    }

    pub fn subscribed(&self, id: u16) -> bool {
        if id == RAW_ID && self.confirmed.len() < RAW_ID as usize {
            return self.raw_tx && !self.pending.as_ref().is_some_and(|p| p.request == Request::Raw(Raw::Stop));
        }
        self.confirmed[id as usize - 1]
            && !self.pending.as_ref().is_some_and(|p| p.request == Request::Change(id, false))
    }

    // 等待 ACK 时仍处理客户端的加入和退出，确认后再比较当前需求。
    pub fn schedule(&mut self, clients: &mut [Client], generation: u32) -> io::Result<Duration> {
        let now = Instant::now();
        if let Some(p) = &mut self.pending {
            if now >= p.deadline {
                if p.retries == 0 || p.sent != p.bytes.len() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                p.retries -= 1;
                p.sent = 0;
                p.deadline = now + TIMEOUT;
            }
            return Ok(p.deadline.saturating_duration_since(now));
        }
        // USB 枚举和重置在工作线程中完成，收到 Ready 后才计 HELLO 超时。
        let Some(board) = &self.board else { return Ok(Duration::from_secs(1)) };
        for ch in &board.tx {
            let want = clients.iter().any(|c| c.find(Role::Tx, ch.id).is_some());
            if want != self.confirmed[ch.id as usize - 1] {
                self.begin(Request::Change(ch.id, want))?;
                return Ok(TIMEOUT);
            }
        }
        if board.raw_available() {
            let want = clients.iter().any(|c| c.find(Role::Tx, RAW_ID).is_some());
            if want != self.raw_tx {
                self.begin(Request::Raw(if want { Raw::Listen } else { Raw::Stop }))?;
                return Ok(TIMEOUT);
            }
            if clients.iter().any(|c| c.find(Role::Writer, RAW_ID).is_some_and(|h| h.waiting != 0)) {
                self.begin(Request::Raw(Raw::Write))?;
                return Ok(TIMEOUT);
            }
        }
        if !self.online {
            self.online = true;
            for client in &mut *clients {
                client.online(generation);
            }
        }
        // 查询发出后还能继续写。迟到的心跳回复不能覆盖后续写入。
        let through = self.commands.front().map_or(self.last_queued_ns, |cmd| cmd.queued_ns - 1);
        if clients.iter().any(|c| c.stats_ready(through)) || now >= self.heartbeat {
            self.begin(Request::Stats { through })?;
            return Ok(TIMEOUT);
        }
        if let Some((_, key)) = clients.iter().find_map(|c| c.schema_request) {
            self.begin(Request::Schema(key))?;
            return Ok(TIMEOUT);
        }
        if clients.iter().any(|c| !c.tx_queries.is_empty()) {
            self.begin(Request::NextTx(board.tx.len() as u16 + 1))?;
            return Ok(TIMEOUT);
        }
        Ok(self.heartbeat.saturating_duration_since(now))
    }

    pub fn poll_fd(&self) -> linux::PollFd {
        let writing = !self.commands.is_empty()
            || self.pending.as_ref().is_some_and(|p| p.sent < p.bytes.len());
        match &self.link {
            Link::Serial(file) => linux::PollFd::new(file, writing),
            Link::Usb(worker) => worker.poll_fd(writing),
        }
    }

    pub fn service(
        &mut self,
        fd: &linux::PollFd,
        clients: &mut [Client],
        uid: &mut Option<[u8; 12]>,
        generation: u32,
    ) -> io::Result<()> {
        if fd.failed() {
            // 对端退出时 poll 可同时给出 HUP 和可读，先按序取完已投递的完成事件。
            if fd.readable() && matches!(self.link, Link::Usb(_)) {
                return self.read(clients, uid, generation);
            }
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if fd.readable() {
            self.read(clients, uid, generation)?;
        }
        if fd.writable() {
            self.write()?;
        }
        Ok(())
    }

    fn write(&mut self) -> io::Result<()> {
        let cmd = self.commands.front_mut();
        let control = self.pending.as_mut().filter(|p| p.sent < p.bytes.len());
        // 已开始的帧不可交错。帧间优先提交管理请求。
        let (bytes, sent, command) = match (cmd, control) {
            (Some(p), _) if p.sent != 0 => (&p.bytes, &mut p.sent, true),
            (_, Some(p)) => (&p.bytes, &mut p.sent, false),
            (Some(p), _) => (&p.bytes, &mut p.sent, true),
            _ => return Ok(()),
        };
        let file = match &mut self.link {
            Link::Serial(file) => file,
            Link::Usb(worker) => {
                worker.submit(bytes);
                if command {
                    *sent = bytes.len();
                }
                return Ok(());
            }
        };
        match file.write(&bytes[*sent..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => *sent += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        }
        if command && *sent == bytes.len() {
            self.commands.pop_front();
        }
        Ok(())
    }

    fn read(&mut self, clients: &mut [Client], uid: &mut Option<[u8; 12]>, generation: u32) -> io::Result<()> {
        let mut buf;
        let packet;
        let mut input = match &mut self.link {
            Link::Serial(file) => {
                buf = [0; 4096];
                match file.read(&mut buf) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    result => &buf[..result?],
                }
            }
            Link::Usb(worker) => match worker.read()? {
                Event::Ready => return self.begin(Request::Hello),
                Event::Sent => {
                    if self.commands.front().is_some_and(|p| p.sent != 0) {
                        self.commands.pop_front();
                    } else if let Some(p) = &mut self.pending {
                        p.sent = p.bytes.len();
                    }
                    return Ok(());
                }
                Event::Input(bytes) => {
                    packet = bytes;
                    &packet[..]
                }
            },
        };
        while !input.is_empty() {
            let Some(msg) = self.codec.next(&mut input).map_err(protocol)? else { continue };
            if msg.id != 0 {
                let idx = msg.id as usize - 1;
                let Some(board) = &self.board else { continue };
                let accepted = if msg.id == RAW_ID && self.raw_tx {
                    msg.payload.len() <= board.max_payload as usize
                } else {
                    board.tx.get(idx).is_some_and(|ch| self.confirmed[idx] && msg.payload.len() == ch.size as usize)
                };
                if !accepted {
                    continue;
                }
                let at = trobot_protocol::trobot::now_ns();
                for client in &mut *clients {
                    client.deliver(Role::Tx, msg.id, generation, at, msg.payload);
                }
                continue;
            }
            let Some(p) = self.pending.as_ref() else { continue };
            if p.sent != p.bytes.len() {
                continue;
            }
            let subscription = matches!(p.request, Request::Change(..) | Request::Raw(..));
            match p.request {
                Request::Hello | Request::Channels => match self.scan.receive(msg).map_err(protocol)? {
                    Progress::Ignored => continue,
                    Progress::Next => {
                        self.begin(Request::Channels)?;
                        continue;
                    }
                    Progress::Ready(board) => {
                        if *uid.get_or_insert(board.uid) != board.uid {
                            let actual = device::discovery::format_uid(&board.uid);
                            return Err(io::Error::other(format!("different device UID ({actual})")));
                        }
                        self.confirmed = vec![false; board.tx.len()];
                        self.codec.configure(&board);
                        self.board = Some(board);
                    }
                },
                Request::NextTx(id) => {
                    let board = self.board.as_mut().unwrap();
                    match self.scan.extend_tx(board, id, msg).map_err(protocol)? {
                        Progress::Ignored => continue,
                        Progress::Next => {
                            self.confirmed.push(false);
                            if let Codec::Usb(rx) = &mut self.codec {
                                rx.append_tx(board.tx.last().unwrap());
                            }
                        }
                        Progress::Ready(()) => {
                            for client in &mut *clients {
                                client.fail_tx_queries(NOT_FOUND);
                            }
                        }
                    }
                }
                Request::Raw(action) => {
                    let status = match self.scan.raw(action).receive(msg) {
                        Ok(Progress::Ignored) => continue,
                        Ok(_) => {
                            if action != Raw::Write {
                                self.raw_tx = action == Raw::Listen;
                            }
                            0
                        }
                        Err(device::Error::Status(3)) if action == Raw::Write => NOT_FOUND,
                        Err(device::Error::Status(1 | 7)) if action != Raw::Stop => INVALID,
                        Err(e) => return Err(protocol(e)),
                    };
                    if action != Raw::Stop {
                        let role = if action == Raw::Write { Role::Writer } else { Role::Tx };
                        for client in &mut *clients {
                            client.confirm(role, RAW_ID, status);
                        }
                    }
                }
                Request::Change(id, on) => {
                    let idx = id as usize - 1;
                    let ch = &self.board.as_ref().unwrap().tx[idx];
                    let status = match self.scan.subscription(ch, on).receive(msg) {
                        Ok(Progress::Ignored) => continue,
                        Ok(_) => {
                            self.confirmed[idx] = on;
                            0
                        }
                        Err(device::Error::Status(3)) if on => NOT_FOUND,
                        Err(device::Error::Status(1 | 4 | 7)) if on => IO,
                        Err(e) => return Err(protocol(e)),
                    };
                    if on {
                        for client in &mut *clients {
                            client.confirm(Role::Tx, id, status);
                        }
                    }
                }
                Request::Schema(key) => {
                    let ch = &self.board.as_ref().unwrap().channels(key.dir)[key.id as usize - 1];
                    let result = match self.scan.field_reply(key, ch.size, msg) {
                        Ok(None) => continue,
                        Ok(Some(body)) => Field(body),
                        Err(device::Error::Status(1)) => SchemaError(INVALID),
                        Err(device::Error::Status(3)) => SchemaError(NOT_FOUND),
                        Err(device::Error::Status(4)) => SchemaError(NO_SCHEMA),
                        Err(device::Error::Status(5)) => SchemaError(BUSY),
                        Err(e @ device::Error::Status(6)) => return Err(protocol(e)),
                        Err(_) => SchemaError(IO),
                    };
                    for client in &mut *clients {
                        if let Some((request, wanted)) = client.schema_request && wanted == key {
                            client.schema_request = None;
                            client.reply(request, result);
                        }
                    }
                }
                Request::Stats { through } => {
                    if let Progress::Ignored = self.scan.stats().receive(msg).map_err(protocol)? {
                        continue;
                    }
                    let counters = msg.payload[4..].try_into().unwrap();
                    for client in &mut *clients {
                        client.stats(counters, through);
                    }
                }
            }
            self.pending = None;
            self.heartbeat = Instant::now() + Duration::from_secs(1);
            // 恢复时，最后一个订阅 ACK 和首条业务消息可能在同一次 read 中。
            if !self.online && subscription {
                self.schedule(clients, generation)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
fn device_with_tx(ch: device::discovery::Channel) -> (Device, std::os::unix::net::UnixStream) {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use trobot_protocol::device::SERIAL_LIMIT;

    let board = Board {
        name: "chassis".into(), uid: [0; 12], max_payload: 480, tx: vec![ch], rx: Vec::new(),
    };
    let (port, peer) = UnixStream::pair().unwrap();
    let mut dev = Device::new(
        Link::Serial(File::from(OwnedFd::from(port))),
        Codec::Serial(SerialRx::default()),
        Discovery::new(1, SERIAL_LIMIT),
    );
    dev.board = Some(board);
    dev.confirmed = vec![false];
    (dev, peer)
}

#[test]
fn raw_acquire_waits_for_receiver_and_fails_on_disconnect() {
    use std::os::unix::net::UnixStream;
    use trobot_protocol::device::discovery::Channel;
    use trobot_protocol::ipc::{Frame, Mode, OFFLINE};

    let (socket, mut reader) = UnixStream::pair().unwrap();
    let mut clients = [Client::new(socket)];
    let (mut dev, mut peer) = device_with_tx(Channel { id: 1, name: "raw".into(), size: 4 });
    dev.online = true;
    let bytes = Channel { id: RAW_ID, name: String::new(), size: 480 };
    clients[0].register(Role::Writer, &bytes, Mode::Queue, 5);
    dev.schedule(&mut clients, 1).unwrap();
    dev.write().unwrap();
    assert!(!clients[0].writing());
    let ack = Message { id: 0, payload: &[0x88, 3, 1, 0] };
    peer.write_all(&ack.encode_serial().unwrap()).unwrap();
    dev.read(&mut clients, &mut Some([0; 12]), 1).unwrap();
    assert!(clients[0].handles.is_empty());
    clients[0].register(Role::Writer, &bytes, Mode::Queue, 6);
    clients[0].offline(2);
    assert!(clients[0].handles.is_empty());
    while clients[0].writing() {
        clients[0].flush().unwrap();
    }
    drop(clients);
    let mut buf = Vec::new();
    for (request, status) in [(5, NOT_FOUND), (6, OFFLINE)] {
        let frame = Frame::read_from(&mut reader, &mut buf).unwrap();
        assert_eq!(frame, Frame { request, op: AcquireError(status) });
    }
}

#[test]
fn stats_after_waits_for_a_query_sent_after_the_write() {
    use std::os::unix::net::UnixStream;
    use trobot_protocol::device::discovery::Channel;
    use trobot_protocol::ipc::Frame;

    let (socket, mut reader) = UnixStream::pair().unwrap();
    let mut clients = [Client::new(socket)];
    let ch = Channel { id: 1, name: "speed".into(), size: 1 };
    let (mut dev, mut peer) = device_with_tx(ch);
    dev.online = true;
    dev.schedule(&mut clients, 1).unwrap();
    dev.write().unwrap(); // 心跳已发出，但回复尚未到达。
    dev.last_queued_ns = 42;
    let bytes = Message { id: 1, payload: &[10] }.encode_serial().unwrap();
    dev.commands.push_back(Command {
        owner: 1, id: 1, queued_ns: 42, handle: 1, request: 1, bytes, sent: 0,
    });
    clients[0].stats_request = 7;
    clients[0].stats_after = 42;
    dev.write().unwrap();
    assert!(dev.commands.is_empty());

    let mut answer = |dev: &mut Device, clients: &mut [Client], rid, accepted| {
        let mut payload = [0; 36];
        payload[0] = 0x86;
        payload[2] = rid;
        payload[20] = accepted;
        peer.write_all(&Message { id: 0, payload: &payload }.encode_serial().unwrap()).unwrap();
        dev.read(clients, &mut Some([0; 12]), 1).unwrap();
    };
    answer(&mut dev, &mut clients, 1, 0);
    assert!(!clients[0].writing());
    dev.schedule(&mut clients, 1).unwrap();
    dev.write().unwrap();
    answer(&mut dev, &mut clients, 2, 1);
    clients[0].flush().unwrap();
    drop(clients);
    let mut buf = Vec::new();
    let reply = Frame::read_from(&mut reader, &mut buf).unwrap();
    assert_eq!(reply.request, 7);
    assert!(matches!(reply.op, Counters { device, .. } if device[16] == 1));
}

#[test]
fn restored_subscription_keeps_sample_after_ack() {
    use std::os::unix::net::UnixStream;
    use trobot_protocol::device::discovery::Channel;
    use trobot_protocol::ipc::{Frame, Mode};

    let (socket, mut reader) = UnixStream::pair().unwrap();
    let mut client = Client::new(socket);
    let ch = Channel { id: 1, name: "speed".into(), size: 1 };
    let handle = client.register(Role::Tx, &ch, Mode::Queue, 0);
    let mut clients = [client];
    let (mut dev, mut peer) = device_with_tx(ch);
    dev.schedule(&mut clients, 2).unwrap();
    dev.write().unwrap();
    let ack = Message { id: 0, payload: &[0x84, 0, 1, 0, 1, 0] };
    let sample = Message { id: 1, payload: &[42] };
    peer.write_all(&[ack.encode_serial().unwrap(), sample.encode_serial().unwrap()].concat()).unwrap();
    dev.read(&mut clients, &mut Some([0; 12]), 2).unwrap();
    while clients[0].writing() {
        clients[0].flush().unwrap();
    }
    drop(clients);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    let mut input = bytes.as_slice();
    let state = Frame::decode(&mut input).unwrap().unwrap();
    assert_eq!(state.op, State { generation: 2, online: true });
    let frame = Frame::decode(&mut input).unwrap().unwrap();
    assert!(matches!(frame.op, Data { generation: 2, handle: h, data: [42], .. } if h == handle));
    assert!(input.is_empty());
}

#[test]
fn restoring_two_channels_delivers_both_first_samples_after_online() {
    use std::os::unix::net::UnixStream;
    use trobot_protocol::device::discovery::Channel;
    use trobot_protocol::ipc::{Frame, Mode};

    let (socket, mut reader) = UnixStream::pair().unwrap();
    let mut client = Client::new(socket);
    let speed = Channel { id: 1, name: "speed".into(), size: 1 };
    let temp = Channel { id: 2, name: "temp".into(), size: 1 };
    let first = client.register(Role::Tx, &speed, Mode::Queue, 0);
    let second = client.register(Role::Tx, &temp, Mode::Queue, 0);
    let (mut dev, mut peer) = device_with_tx(speed);
    dev.board.as_mut().unwrap().tx.push(temp);
    dev.confirmed.push(false);
    client.rebind(dev.board.as_ref().unwrap());
    let mut clients = [client];
    dev.schedule(&mut clients, 2).unwrap();
    for id in [1u8, 2] {
        assert!(!clients[0].writing());
        dev.write().unwrap();
        let ack = Message { id: 0, payload: &[0x84, 0, id, 0, id, 0] };
        let sample = Message { id: id.into(), payload: &[40 + id] };
        peer.write_all(&[ack.encode_serial().unwrap(), sample.encode_serial().unwrap()].concat()).unwrap();
        dev.read(&mut clients, &mut Some([0; 12]), 2).unwrap();
    }
    while clients[0].writing() {
        clients[0].flush().unwrap();
    }
    drop(clients);
    let mut buf = Vec::new();
    let state = Frame::read_from(&mut reader, &mut buf).unwrap();
    assert_eq!(state.op, State { generation: 2, online: true });
    for (expected, byte) in [(first, 41), (second, 42)] {
        let frame = Frame::read_from(&mut reader, &mut buf).unwrap();
        assert!(matches!(frame.op, Data { generation: 2, handle, data, .. }
            if handle == expected && data == [byte]));
    }
}

#[test]
fn subscriber_leaves_before_ack_and_another_joins_during_unsubscribe() {
    use std::os::unix::net::UnixStream;
    use trobot_protocol::device::discovery::Channel;
    use trobot_protocol::ipc::Mode;

    let ch = Channel { id: 1, name: "speed".into(), size: 1 };
    let (socket, _reader) = UnixStream::pair().unwrap();
    let mut client = Client::new(socket);
    client.register(Role::Tx, &ch, Mode::Queue, 42);
    let mut clients = [client];
    let (mut dev, mut peer) = device_with_tx(ch);
    dev.online = true;
    let mut ack = |dev: &mut Device, clients: &mut [Client], op, rid| {
        let msg = Message { id: 0, payload: &[op, 0, rid, 0, 1, 0] };
        peer.write_all(&msg.encode_serial().unwrap()).unwrap();
        dev.read(clients, &mut Some([0; 12]), 1).unwrap();
    };

    // 第一位订阅者已退出，迟到的确认需要补一次退订。
    dev.begin(Request::Change(1, true)).unwrap();
    dev.write().unwrap();
    ack(&mut dev, &mut [], 0x84, 1);
    dev.schedule(&mut [], 1).unwrap();
    assert!(matches!(dev.pending.as_ref().unwrap().request, Request::Change(1, false)));
    dev.write().unwrap();

    assert!(!dev.subscribed(1));
    ack(&mut dev, &mut clients, 0x85, 2);
    dev.schedule(&mut clients, 1).unwrap();
    assert!(!clients[0].writing());
    assert!(matches!(dev.pending.as_ref().unwrap().request, Request::Change(1, true)));
    dev.write().unwrap();
    ack(&mut dev, &mut clients, 0x84, 3);
    assert!(dev.subscribed(1));
    assert!(clients[0].writing());
    assert_eq!(clients[0].handles[0].waiting, 0);
}

#[test]
fn missing_subscription_translates_device_status_to_ipc() {
    use std::os::unix::net::UnixStream;
    use trobot_protocol::device::discovery::Channel;
    use trobot_protocol::ipc::Mode;

    let ch = Channel { id: 1, name: "speed".into(), size: 1 };
    let (socket, mut reader) = UnixStream::pair().unwrap();
    let mut client = Client::new(socket);
    client.register(Role::Tx, &ch, Mode::Queue, 14);
    let mut clients = [client];
    let (mut dev, mut peer) = device_with_tx(ch);
    dev.online = true;
    dev.schedule(&mut clients, 1).unwrap();
    dev.write().unwrap();
    let ack = Message { id: 0, payload: &[0x84, 3, 1, 0] };
    peer.write_all(&ack.encode_serial().unwrap()).unwrap();
    dev.read(&mut clients, &mut Some([0; 12]), 1).unwrap();
    assert!(clients[0].handles.is_empty());
    clients[0].flush().unwrap();
    drop(clients);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, [0, 0, 0, 0, 1, 0x84, 2, 0, 14, 0, 0, 0]);
}
