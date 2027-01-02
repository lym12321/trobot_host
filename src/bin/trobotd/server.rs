mod client;
mod device;
mod linux;
mod mount;
mod usb;

use client::{Client, Role};
use device::{Command, Device};
use linux::PollFd;
use mount::{Config, Target};
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use trobot_protocol::device::{Baud, Message};
use trobot_protocol::device::discovery::{self, Direction::Tx, FieldKey, RAW_ID, format_uid};
use trobot_protocol::ipc::{self, BUSY, Frame, INVALID, IO, Mode, NOT_FOUND, OFFLINE, Operation::*, SIZE};
use trobot_protocol::trobot::now_ns;

const LIMIT: u16 = 9;
const RETRY: Duration = Duration::from_secs(1);

struct Port {
    target: Target,
    clients: Vec<Client>,
    device: Option<Device>,
    uid: Option<[u8; 12]>,
    last_name: String,
    generation: u32,
}

impl Port {
    fn info(&self) -> Option<ipc::DeviceInfo<'_>> {
        let online = self.device.as_ref().filter(|d| d.online);
        if online.is_none() && self.clients.is_empty() {
            return None;
        }
        Some(ipc::DeviceInfo {
            uid: self.uid.as_ref()?,
            name: online.map_or(&self.last_name, |dev| &dev.board.as_ref().unwrap().name),
            online: online.is_some(),
            transport: Some(self.target.transport()),
        })
    }

    fn request(&mut self, idx: usize, frame: Frame<'_>) -> Result<(), u16> {
        let request = frame.request;
        let client = &mut self.clients[idx];
        let owner = client.socket.as_raw_fd();
        if let Close(number) = frame.op {
            let i = client.handles.iter().position(|h| h.number == number && h.waiting == 0)
                .ok_or(NOT_FOUND)?;
            let h = client.handles.swap_remove(i);
            if h.role == Role::Writer {
                if let Some(dev) = &mut self.device {
                    dev.cancel(owner, Some(number));
                }
            } else {
                client.discard(Some(number));
            }
            client.reply(request, Closed);
            return Ok(());
        }
        let dev = self.device.as_mut().filter(|d| d.online).ok_or(OFFLINE)?;
        let board = dev.board.as_ref().unwrap();
        let generation = self.generation;
        let (role, name, mode) = match frame.op {
            Catalog { dir, id } => {
                let idx = id.checked_sub(1).ok_or(NOT_FOUND)?;
                let ch = board.channels(dir).get(idx as usize).ok_or(NOT_FOUND)?;
                client.reply(request, Entry { dir, id, name: &ch.name, size: ch.size });
                return Ok(());
            }
            Channel { dir, name } | Schema { dir, name, .. } => {
                let ch = board.channels(dir).iter().find(|c| c.name == name).ok_or(NOT_FOUND)?;
                if let Schema { index, .. } = frame.op {
                    if client.schema_request.is_some() {
                        return Err(BUSY);
                    }
                    client.schema_request = Some((request, FieldKey { dir, id: ch.id, index }));
                } else {
                    client.reply(request, ChannelInfo { generation, id: ch.id, size: ch.size });
                }
                return Ok(());
            }
            Subscribe { name, mode } => (Role::Tx, name, mode),
            SubscribeBytes => (Role::Tx, "", Mode::Queue),
            AcquireBytes => (Role::Writer, "", Mode::Queue),
            Observe { name, mode } => (Role::Observer, name, mode),
            RecordRx(name) => (Role::Observer, name, Mode::Queue),
            Acquire(name) => (Role::Writer, name, Mode::Queue),
            Write { generation: written, handle, data } => {
                if written != generation {
                    return Err(ipc::STALE);
                }
                let h = client.handles.iter().find(|h| h.role == Role::Writer && h.number == handle && h.waiting == 0)
                    .ok_or(BUSY)?;
                if data.len() > h.size as usize || (!h.name.is_empty() && data.len() != h.size as usize) {
                    return Err(SIZE);
                }
                if dev.commands.len() >= dev.command_limit() {
                    return Err(LIMIT);
                }
                let id = h.id;
                let bytes = dev.codec.encode(Message { id, payload: data }).map_err(|_| SIZE)?;
                // 不同 Writer 的请求号可重复，入队时间在本次会话内严格递增。
                let at = now_ns().max(dev.last_queued_ns + 1);
                dev.last_queued_ns = at;
                dev.commands.push_back(Command { owner, id, queued_ns: at, handle, request, bytes, sent: 0 });
                client.reply(request, Written);
                for peer in &mut self.clients {
                    peer.deliver(Role::Observer, id, generation, at, data);
                }
                return Ok(());
            }
            Stats | StatsAfter(_) => {
                if client.stats_request != 0 {
                    return Err(BUSY);
                }
                client.stats_request = request;
                client.stats_after = match frame.op {
                    StatsAfter(at) => at.min(dev.last_queued_ns),
                    _ => 0,
                };
                return Ok(());
            }
            _ => return Err(INVALID),
        };
        // 空请求体独占此路径，具名通道始终有非空名称。
        let raw;
        let ch = if name.is_empty() {
            if !board.raw_available() {
                return Err(INVALID);
            }
            raw = discovery::Channel { id: RAW_ID, size: board.max_payload, name: String::new() };
            &raw
        } else {
            let channels = if role == Role::Tx { &board.tx } else { &board.rx };
            channels.iter().find(|c| c.name == name).ok_or(NOT_FOUND)?
        };
        let id = ch.id;
        let size = ch.size;
        let record = matches!(frame.op, RecordRx(_));
        let handle = if let Some(h) = client.find(role, id) {
            if h.waiting != 0 || h.mode != mode || h.record_after.is_some() != record {
                return Err(BUSY);
            }
            h.number
        } else {
            if role == Role::Writer && self.clients.iter().any(|c| c.find(role, id).is_some()) {
                return Err(BUSY);
            }
            if (role == Role::Tx && !dev.subscribed(id)) || matches!(frame.op, AcquireBytes) {
                self.clients[idx].register(role, ch, mode, request);
                return Ok(());
            }
            let client = &mut self.clients[idx];
            let number = client.register(role, ch, mode, 0);
            if record {
                client.handles.last_mut().unwrap().record_after = Some(dev.last_queued_ns);
            }
            number
        };
        let op = match role {
            Role::Tx => Subscribed { handle, size },
            Role::Observer => Observed { handle, size },
            Role::Writer => Acquired { handle, size },
        };
        self.clients[idx].reply(request, op);
        Ok(())
    }

    fn defer_tx(&mut self, idx: usize, raw: &[u8]) -> Result<(), u16> {
        let board = self.device.as_ref().and_then(|dev| dev.board.as_ref()).ok_or(OFFLINE)?;
        if board.tx.len() == u16::MAX as usize {
            return Err(NOT_FOUND);
        }
        // 只暂存已校验的完整查询帧，其他请求和已有订阅照常处理。
        let queries = &mut self.clients[idx].tx_queries;
        if queries.len() + raw.len() > ipc::MAX_FRAME {
            return Err(LIMIT);
        }
        queries.extend_from_slice(raw);
        Ok(())
    }

    fn remove_closed(&mut self) {
        self.clients.retain(|c| {
            if c.dead {
                if let Some(dev) = &mut self.device {
                    dev.cancel(c.socket.as_raw_fd(), None);
                }
            }
            !c.dead
        });
    }

    fn disconnect(&mut self, error: io::Error) {
        let Some(dev) = self.device.take() else { return };
        let Some(uid) = self.uid.filter(|_| dev.online) else {
            eprintln!("{}: {error}", self.target);
            for client in &mut self.clients {
                client.discard(None);
            }
            return;
        };
        self.last_name = dev.board.unwrap().name;
        eprintln!("{}: {} offline ({}): {error}", self.target, self.last_name, format_uid(&uid));
        let generation = self.generation;
        self.generation += 1;
        let failed_ns = now_ns().max(dev.last_queued_ns);
        for c in &mut self.clients {
            let owner = c.socket.as_raw_fd();
            for cmd in &dev.commands {
                if cmd.owner == owner {
                    c.write_failed += 1;
                    c.reply(0, WriteFailed { generation, request: cmd.request, handle: cmd.handle });
                }
                if let Some(h) = c.find(Role::Observer, cmd.id)
                    && h.record_after.is_some_and(|start| cmd.queued_ns > start)
                {
                    c.reply(0, RxFailed {
                        generation, handle: h.number, queued_ns: cmd.queued_ns, failed_ns,
                        request: cmd.request, writer: cmd.handle,
                    });
                }
            }
            c.offline(self.generation);
        }
    }
}

struct Server {
    config: Config,
    ports: Vec<Port>,
    unbound: Vec<Client>,
    max_generation: u32,
    scan: Scan,
}

#[derive(Default)]
struct Scan {
    usb: Option<Instant>,
    serial: Option<Instant>,
}

impl Scan {
    fn retry(&mut self, target: &Target) {
        let next = match target {
            Target::Serial(_) => &mut self.serial,
            Target::Bulk(_) | Target::Cdc { .. } => &mut self.usb,
        };
        next.get_or_insert_with(|| Instant::now() + RETRY);
    }
}

#[derive(Clone, Copy)]
struct ClientId {
    port: Option<usize>,
    idx: usize,
}

impl Server {
    fn client(&mut self, id: ClientId) -> &mut Client {
        match id.port {
            Some(i) => &mut self.ports[i].clients[id.idx],
            None => &mut self.unbound[id.idx],
        }
    }

    fn resolve(&self, op: ipc::Operation<'_>) -> Result<usize, u16> {
        let mut found = None;
        let mut online = false;
        let mut offline_match = false;
        for (i, port) in self.ports.iter().enumerate() {
            let Some(info) = port.info() else { continue };
            online |= info.online;
            match op {
                OpenName(name) if name == info.name => {}
                OpenUid(uid) if uid == info.uid => {}
                _ => continue,
            }
            if !info.online {
                offline_match = true;
            } else if found.replace(i).is_some() {
                return Err(ipc::AMBIGUOUS);
            }
        }
        found.ok_or(if online && !offline_match { NOT_FOUND } else { OFFLINE })
    }

    fn request(&mut self, id: &mut ClientId, frame: Frame<'_>, raw: &[u8]) -> Result<(), u16> {
        match frame.op {
            List | ListTransports => {
                let mut entries: Vec<_> = self.ports.iter().filter_map(Port::info).collect();
                if matches!(frame.op, List) {
                    for entry in &mut entries {
                        entry.transport = None;
                    }
                }
                let body = ipc::list_body(&entries).map_err(|_| IO)?;
                self.client(*id).reply(frame.request, Listed(&body));
            }
            OpenName(_) | OpenUid(_) if id.port.is_none() => {
                let i = self.resolve(frame.op)?;
                let port = &mut self.ports[i];
                let mut client = self.unbound.swap_remove(id.idx);
                client.reply(frame.request, Opened {
                    uid: port.uid.as_ref().unwrap(), generation: port.generation,
                });
                // 同一次 read 里 OPEN 后面的请求和残帧都属于新端口。
                *id = ClientId { port: Some(i), idx: port.clients.len() };
                port.clients.push(client);
            }
            OpenName(_) | OpenUid(_) => return Err(INVALID),
            _ => {
                let port = &mut self.ports[id.port.ok_or(INVALID)?];
                return match port.request(id.idx, frame) {
                    Err(NOT_FOUND) if matches!(frame.op,
                        Catalog { dir: Tx, id: 1.. } | Channel { dir: Tx, .. }
                        | Schema { dir: Tx, .. } | Subscribe { .. }
                    ) => port.defer_tx(id.idx, raw),
                    result => result,
                };
            }
        }
        Ok(())
    }

    fn read_client(&mut self, id: &mut ClientId) -> io::Result<()> {
        let bytes = self.client(*id).read()?;
        let consumed = self.process_frames(id, &bytes)?;
        self.client(*id).keep(bytes, consumed);
        Ok(())
    }

    fn process_frames(&mut self, id: &mut ClientId, bytes: &[u8]) -> io::Result<usize> {
        let mut input = bytes;
        while !input.is_empty() && !self.client(*id).dead {
            let raw = input;
            let status = match Frame::decode(&mut input) {
                Ok(Some(frame)) => match self.request(id, frame, &raw[..raw.len() - input.len()]) {
                    Ok(()) => continue,
                    Err(status) => status,
                },
                Ok(None) => break,
                Err(ipc::Error::Body) => INVALID,
                Err(ipc::Error::Header) => return Err(io::ErrorKind::InvalidData.into()),
            };
            let reply = Frame::error_reply(raw, status).map_err(|_| io::ErrorKind::InvalidData)?;
            self.client(*id).reply(reply.request, reply.op);
        }
        Ok(bytes.len() - input.len())
    }

    fn service_client(&mut self, mut id: ClientId, fd: &PollFd) {
        if fd.failed() || (fd.readable() && self.read_client(&mut id).is_err())
            || (fd.writable() && self.client(id).flush().is_err())
        {
            self.client(id).dead = true;
        }
    }

    fn discover(&mut self, scan_usb: bool) {
        let mut missing = self.config.serial.len();
        for target in self.config.targets(scan_usb) {
            if matches!(target, Target::Serial(_)) {
                missing -= 1;
            }
            if self.ports.iter().any(|p| p.device.is_some() && p.target == target) {
                continue;
            }
            let baud = self.config.serial(&target).map_or(Baud::default(), |s| s.baud);
            match Device::open(&target, baud) {
                Ok(dev) => self.ports.push(Port {
                    target, clients: Vec::new(), device: Some(dev),
                    uid: None, last_name: String::new(), generation: 0,
                }),
                Err(e) => {
                    eprintln!("{target}: {e}");
                    self.scan.retry(&target);
                }
            }
        }
        if missing != 0 {
            self.scan.serial = Some(Instant::now() + RETRY);
        }
    }

    fn disconnect(&mut self, i: usize, error: io::Error) {
        let port = &mut self.ports[i];
        port.disconnect(error);
        // 回收无人等待的会话后，仅保留代数上界，避免同一 UID 再次从 1 开始。
        self.max_generation = self.max_generation.max(port.generation);
        self.scan.retry(&port.target);
    }

    fn service_device(&mut self, i: usize, fd: &PollFd) -> io::Result<()> {
        let port = &mut self.ports[i];
        let dev = port.device.as_mut().unwrap();
        let was_online = dev.online;
        let tx_count = dev.board.as_ref().map_or(0, |b| b.tx.len());
        let mut uid = port.uid.or_else(|| self.config.serial(&port.target).and_then(|s| s.uid));
        dev.service(fd, &mut port.clients, &mut uid, port.generation)?;
        if was_online {
            if dev.board.as_ref().unwrap().tx.len() != tx_count {
                for idx in 0..port.clients.len() {
                    let mut id = ClientId { port: Some(i), idx };
                    let queries = std::mem::take(&mut self.client(id).tx_queries);
                    self.process_frames(&mut id, &queries)?;
                }
            }
            return Ok(());
        }
        if dev.board.is_none() {
            return Ok(());
        }
        if port.uid.is_none() {
            let uid = uid.unwrap();
            self.attach(i, uid)?;
            let port = &mut self.ports[i];
            if let Some(s) = self.config.serial(&port.target) {
                s.uid = Some(uid);
            }
            port.device.as_mut().unwrap().schedule(&mut port.clients, port.generation)?;
        }
        let port = &self.ports[i];
        if let Some(board) = port.info() && board.online {
            eprintln!("{}: {} online ({})", port.target, board.name, format_uid(board.uid));
        }
        Ok(())
    }

    fn attach(&mut self, i: usize, uid: [u8; 12]) -> io::Result<()> {
        if let Some(old) = self.ports.iter_mut().find(|p| p.uid == Some(uid)) {
            if old.device.is_some() {
                return Err(io::Error::other(format!("UID conflict with {} ({})", old.target, format_uid(&uid))));
            }
            // 只迁移逻辑会话。本轮 poll 的物理设备和 fd 顺序保持一致。
            old.uid = None;
            let generation = old.generation;
            let mut clients = std::mem::take(&mut old.clients);
            let port = &mut self.ports[i];
            let dev = port.device.as_mut().unwrap();
            let board = dev.board.as_ref().unwrap();
            for client in &mut clients {
                client.rebind(board);
            }
            port.last_name.clone_from(&board.name);
            port.clients = clients;
            port.generation = generation;
        } else {
            self.ports[i].generation = self.max_generation;
        }
        self.ports[i].uid = Some(uid);
        Ok(())
    }

    fn run(&mut self) -> io::Result<()> {
        let (listener, _lock) = linux::listen()?;
        // 先监听再枚举，覆盖启动时刚好插入的板。
        let mut monitor = if self.config.bulk {
            linux::Monitor::new().inspect_err(|e| eprintln!("USB hotplug: {e}, polling once per second")).ok()
        } else {
            None
        };
        self.scan.usb = self.config.bulk.then(Instant::now);
        self.scan.serial = (!self.config.serial.is_empty()).then(Instant::now);
        let mut fds = Vec::new();
        eprintln!("trobotd ready, run 'trobot list' to see boards");
        loop {
            fds.clear();
            fds.push(PollFd::new(&listener, false));
            if let Some(source) = &monitor {
                fds.push(PollFd::new(source, false));
            }
            let first_device = fds.len();
            let now = Instant::now();
            let scan_usb = self.scan.usb.is_some_and(|at| now >= at);
            if scan_usb || self.scan.serial.is_some_and(|at| now >= at) {
                if scan_usb {
                    self.scan.usb = monitor.is_none().then(|| now + RETRY);
                }
                self.scan.serial = None;
                self.discover(scan_usb);
            }
            let mut timeout = Duration::MAX;
            for i in 0..self.ports.len() {
                let port = &mut self.ports[i];
                port.remove_closed();
                let Some(dev) = &mut port.device else { continue };
                match dev.schedule(&mut port.clients, port.generation) {
                    Ok(wait) => {
                        timeout = timeout.min(wait);
                        fds.push(dev.poll_fd());
                    }
                    Err(e) => self.disconnect(i, e),
                }
            }
            let first = fds.len();
            let clients = self.ports.iter().flat_map(|p| &p.clients).chain(&self.unbound);
            fds.extend(clients.map(|c| PollFd::new(&c.socket, c.writing())));
            if let Some(next) = self.scan.usb.into_iter().chain(self.scan.serial).min() {
                timeout = timeout.min(next.saturating_duration_since(Instant::now()));
            }
            let ms = if timeout == Duration::MAX { -1 } else { timeout.as_nanos().div_ceil(1_000_000) as i32 };
            if let Err(e) = linux::wait(&mut fds, ms) {
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }

            // 同轮先处理断开和 CLOSE，再向设备提交队列里的命令。
            let mut sockets = fds[first..].iter();
            for i in 0..self.ports.len() {
                for idx in 0..self.ports[i].clients.len() {
                    self.service_client(ClientId { port: Some(i), idx }, sockets.next().unwrap());
                }
            }
            // OPEN 用 swap_remove 移走连接，倒序处理可保持其余下标有效。
            for (idx, fd) in sockets.enumerate().rev() {
                self.service_client(ClientId { port: None, idx }, fd);
            }
            self.unbound.retain(|c| !c.dead);
            let mut devices = fds[first_device..first].iter();
            for i in 0..self.ports.len() {
                self.ports[i].remove_closed();
                if self.ports[i].device.is_some()
                    && let Err(e) = self.service_device(i, devices.next().unwrap())
                {
                    self.disconnect(i, e);
                }
            }
            self.ports.retain(|p| p.device.is_some() || !p.clients.is_empty());
            if let Some(source) = &mut monitor {
                match source.changed(&fds[1]) {
                    Ok(false) => {}
                    Ok(true) => self.scan.usb = Some(Instant::now()),
                    Err(e) => {
                        eprintln!("USB hotplug: {e}, polling once per second");
                        monitor = None;
                        self.scan.usb = Some(Instant::now());
                    }
                }
            }
            if fds[0].readable() {
                let (socket, _) = listener.accept()?;
                if linux::same_user(&socket) {
                    socket.set_nonblocking(true)?;
                    self.unbound.push(Client::new(socket));
                }
            }
        }
    }
}

fn run() -> io::Result<()> {
    if matches!(std::env::args().nth(1).as_deref(), Some("--help" | "-h")) {
        println!("{}", mount::USAGE);
        return Ok(());
    }
    Server {
        config: Config::load()?, ports: Vec::new(), unbound: Vec::new(), max_generation: 1, scan: Scan::default(),
    }.run()
}

pub fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("trobotd: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
