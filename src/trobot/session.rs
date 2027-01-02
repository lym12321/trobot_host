use super::{Channel, Device, DeviceStats, Error, Event, Mode, Op, Result, RxFailure, Sample, State, Stats};
use crate::ipc::{self, Frame};
use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

const DATA_BUDGET: usize = 256 * 1024;
const CONTROL_LIMIT: usize = 256;
const RETRY: Duration = Duration::from_millis(200);

type Packet = Sample<Arc<[u8]>>;
pub(super) type Shared = Arc<Mutex<Session>>;

pub(super) enum Reply {
    Retry,
    Devices(Vec<Device>),
    Opened([u8; 12]),
    Channel { generation: u32, id: u16, size: u16 },
    Entry(super::Direction, Channel),
    Field(Vec<u8>),
    Stats(Stats),
    Written(u32),
    Closed,
}

#[derive(Default)]
struct Answer {
    result: Option<Result<Reply>>,
    waker: Option<Waker>,
}

struct Pending {
    opcode: u8,
    answer: Weak<Mutex<Answer>>,
}

impl Answer {
    fn finish(target: Weak<Mutex<Self>>, result: Result<Reply>, wake: &mut Vec<Waker>) {
        if let Some(answer) = target.upgrade() {
            let mut answer = answer.lock().unwrap();
            answer.result = Some(result);
            wake.extend(answer.waker.take());
        }
    }
}

async fn wait(answer: Arc<Mutex<Answer>>) -> Result<Reply> {
    poll_fn(|cx| {
        let mut answer = answer.lock().unwrap();
        if let Some(result) = answer.result.take() {
            return Poll::Ready(result);
        }
        answer.waker = Some(cx.waker().clone());
        Poll::Pending
    }).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Tx,
    Observer,
    Recorder,
    Writer,
    Bytes,
    ByteWriter,
}

impl Role {
    fn writer(self) -> bool {
        matches!(self, Self::Writer | Self::ByteWriter)
    }

    pub fn reader(dir: super::Direction) -> Self {
        match dir {
            super::Direction::Tx => Self::Tx,
            super::Direction::Rx => Self::Observer,
        }
    }

    fn bind(self, name: &str, mode: Mode) -> Op<'_> {
        match self {
            Self::Tx => Op::Subscribe { name, mode },
            Self::Observer => Op::Observe { name, mode },
            Self::Recorder => Op::RecordRx(name),
            Self::Writer => Op::Acquire(name),
            Self::Bytes => Op::SubscribeBytes,
            Self::ByteWriter => Op::AcquireBytes,
        }
    }
}

#[derive(Default)]
struct User {
    queue: VecDeque<Packet>,
    // depth 为 0 时按原始采集队列的字节预算丢新，订阅则保留最近 depth 帧。
    depth: usize,
    watched: bool,
    skipped: u64,
    waker: Option<Waker>,
}

impl User {
    fn discard(&mut self) {
        self.skipped += self.queue.len() as u64;
        self.queue.clear();
    }
}

#[derive(Default)]
struct Ready {
    readers: VecDeque<usize>,
    waker: Option<Waker>,
}

impl Ready {
    fn push(&mut self, id: usize, wake: &mut Vec<Waker>) {
        self.readers.push_back(id);
        wake.extend(self.waker.take());
    }

    fn remove(&mut self, id: usize) {
        if self.readers.front() == Some(&id) {
            self.readers.pop_front();
        } else {
            self.readers.retain(|&other| other != id);
        }
    }

    fn consumed(&mut self, id: usize, user: &User) {
        if user.watched {
            self.remove(id);
            if !user.queue.is_empty() {
                self.readers.push_back(id);
            }
        }
    }
}

struct Binding {
    role: Role,
    name: String,
    mode: Mode,
    follow_size: bool,
    size: usize,
    bound: Option<Result<u32>>,
    users: HashMap<usize, User>,
}

impl Binding {
    fn finish(&mut self, result: Result<u32>, ready: &mut Ready, wake: &mut Vec<Waker>) {
        self.bound = Some(result);
        for (&id, user) in &mut self.users {
            if self.role != Role::Recorder {
                user.discard();
            }
            if user.watched && result.is_err() {
                ready.remove(id);
                ready.push(id, wake);
            }
            wake.extend(user.waker.take());
        }
    }

    fn deliver(
        &mut self, generation: u32, host_mono_ns: u64, data: &[u8], ready: &mut Ready, wake: &mut Vec<Waker>,
    ) {
        let sample = Sample { generation, host_mono_ns, data: Arc::<[u8]>::from(data) };
        // 变长消息按本轮上限预算，短帧不能把长帧的队列预算放大。
        let limit = DATA_BUDGET / (size_of_val(&sample) + self.size);
        for (&id, user) in &mut self.users {
            if user.queue.is_empty() && user.watched {
                ready.push(id, wake);
            }
            if user.depth != 0 && user.queue.len() == user.depth {
                user.queue.pop_front();
                user.skipped += 1;
            } else if user.queue.len() >= limit {
                user.skipped += 1;
                continue;
            }
            user.queue.push_back(sample.clone());
            wake.extend(user.waker.take());
        }
    }
}

#[derive(Default)]
pub(super) struct Session {
    socket: Option<Arc<UnixStream>>,
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    error: Option<Error>,
    disconnected: bool,
    uid: Option<[u8; 12]>,
    generation_offset: u32,
    state: State,
    events: VecDeque<Event>,
    rx_failures: VecDeque<RxFailure>,
    event_waker: Option<Waker>,
    ready: Ready,
    next_request: u32,
    next_user: usize,
    pending: HashMap<u32, Pending>,
    retry_at: Option<Instant>,
    waiters: Vec<Weak<Mutex<Answer>>>,
    // 用首次绑定的请求号索引，ACK 到达前同名请求也能共用。
    bindings: HashMap<u32, Binding>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

impl Session {
    fn new(tx: mpsc::SyncSender<Vec<u8>>) -> Shared {
        let mut session = Self::default();
        session.tx = Some(tx);
        Arc::new(Mutex::new(session))
    }

    pub fn connect() -> Result<Shared> {
        let path = ipc::socket_path().map_err(|e| Error::Io(e.kind()))?;
        // 在途请求各占一项，另留一项给定时唤醒。
        let (tx, mut rx) = mpsc::sync_channel(CONTROL_LIMIT + 1);
        let session = Self::new(tx);
        // 工作线程只持弱引用，最后一个 Board 或句柄离开时立即关闭 socket。
        let weak = Arc::downgrade(&session);
        thread::Builder::new().spawn(move || {
            let mut retry = false;
            loop {
                if retry {
                    thread::sleep(RETRY);
                    if weak.strong_count() == 0 {
                        return;
                    }
                }
                let socket = match UnixStream::connect(&path) {
                    Ok(socket) => Arc::new(socket),
                    Err(_) if retry => {
                        let Some(shared) = weak.upgrade() else { return };
                        shared.lock().unwrap().disconnected = true;
                        continue;
                    }
                    Err(e) => return Self::stop(&weak, Error::Io(e.kind())),
                };
                let Some(shared) = weak.upgrade() else { return };
                shared.lock().unwrap().socket = Some(socket.clone());
                drop(shared);

                // 每条连接独占发送队列。写失败只唤醒读线程，由读线程统一处理断线。
                let writer = socket.clone();
                let session = weak.clone();
                if let Err(e) = thread::Builder::new().spawn(move || {
                    Self::write(&session, &writer, rx);
                    let _ = writer.shutdown(Shutdown::Both);
                }) {
                    return Self::stop(&weak, Error::Io(e.kind()));
                }
                let error = Self::read(&weak, &socket);
                let Some(shared) = weak.upgrade() else { return };
                let mut wake = Vec::new();
                let next = shared.lock().unwrap().reconnect(error, &mut wake);
                for waker in wake {
                    waker.wake();
                }
                match next {
                    Ok(queue) => rx = queue,
                    Err(e) => return Self::stop(&weak, e),
                }
                retry = true;
            }
        }).map_err(|e| Error::Io(e.kind()))?;
        Ok(session)
    }

    // 复用发送线程的阻塞等待。没有待恢复通道时不设定时器。
    fn write(weak: &Weak<Mutex<Self>>, socket: &Arc<UnixStream>, rx: mpsc::Receiver<Vec<u8>>) {
        let mut deadline: Option<Instant> = None;
        loop {
            let bytes = match deadline {
                None => match rx.recv() {
                    Ok(bytes) => bytes,
                    Err(_) => return,
                },
                Some(at) if at <= Instant::now() => Vec::new(),
                Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(bytes) => bytes,
                    Err(mpsc::RecvTimeoutError::Timeout) => Vec::new(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                },
            };
            if !bytes.is_empty() {
                if socket.as_ref().write_all(&bytes).is_err() {
                    return;
                }
                continue;
            }
            let mut wake = Vec::new();
            deadline = {
                let Some(shared) = weak.upgrade() else { return };
                let mut s = shared.lock().unwrap();
                if !s.socket.as_ref().is_some_and(|active| Arc::ptr_eq(active, socket)) {
                    return;
                }
                if s.retry_at.is_some_and(|at| at <= Instant::now()) {
                    s.retry_at = None;
                    if s.restore().is_err() {
                        return;
                    }
                    s.wake_waiters(&mut wake);
                }
                s.retry_at
            };
            for waker in wake {
                waker.wake();
            }
        }
    }

    fn schedule_retry(&mut self) {
        if self.state.online && self.retry_at.is_none() {
            self.retry_at = Some(Instant::now() + RETRY);
            // 空消息只唤醒发送线程。队列满时已有唤醒消息在途。
            let _ = self.tx.as_ref().unwrap().try_send(Vec::new());
        }
    }

    fn restore(&mut self) -> Result<()> {
        for (&request, binding) in &self.bindings {
            if binding.bound.is_some() || binding.size == 0 || self.pending.contains_key(&request) {
                continue;
            }
            let op = binding.role.bind(&binding.name, binding.mode);
            let pending = match self.enqueue(Frame { request, op }, Weak::new()) {
                Err(Error::Limit) => {
                    self.schedule_retry();
                    break;
                }
                result => result?,
            };
            self.pending.insert(request, pending);
        }
        Ok(())
    }

    fn wake_waiters(&mut self, wake: &mut Vec<Waker>) {
        for answer in self.waiters.drain(..) {
            Answer::finish(answer, Ok(Reply::Retry), wake);
        }
    }

    pub async fn wait_retry(shared: &Shared) -> Result<()> {
        let answer = Arc::default();
        {
            let mut s = shared.lock().unwrap();
            s.state()?;
            s.waiters.retain(|w| w.strong_count() != 0);
            if s.waiters.len() >= CONTROL_LIMIT {
                return Err(Error::Limit);
            }
            s.waiters.push(Arc::downgrade(&answer));
            s.schedule_retry();
        }
        wait(answer).await.map(|_| ())
    }

    fn read(weak: &Weak<Mutex<Self>>, socket: &UnixStream) -> Error {
        let mut reader = BufReader::new(socket);
        let mut buf = Vec::new();
        let mut wake = Vec::new();
        let error = loop {
            let (frame, opcode) = match Frame::read_with_opcode(&mut reader, &mut buf) {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => break Error::Protocol,
                Err(_) => break Error::Disconnected,
            };
            let Some(shared) = weak.upgrade() else { return Error::Disconnected };
            let result = shared.lock().unwrap().dispatch(frame, opcode, &mut wake);
            for waker in wake.drain(..) {
                waker.wake();
            }
            if let Err(error) = result {
                break error;
            }
            if matches!(frame.op, Op::OpenError(_)) {
                let Some(uid) = shared.lock().unwrap().uid else { continue };
                // OPEN 失败后连接仍未绑定。复用它等待原板，期间没有其他在途请求。
                drop(shared);
                thread::sleep(RETRY);
                let Some(shared) = weak.upgrade() else { return Error::Disconnected };
                if let Err(e) = shared.lock().unwrap().issue(Op::OpenUid(&uid), Weak::new()) {
                    break e;
                }
            }
        };
        if error == Error::Protocol {
            let _ = socket.shutdown(Shutdown::Both);
            // shutdown 后只剩已到达的字节。丢弃它们，避免 Linux 在 close 时向对端发送 ECONNRESET。
            let _ = io::copy(&mut reader, &mut io::sink());
        }
        error
    }

    fn reconnect(&mut self, error: Error, wake: &mut Vec<Waker>) -> Result<mpsc::Receiver<Vec<u8>>> {
        let Some(uid) = self.uid else { return Err(error) };
        if !matches!(error, Error::Disconnected | Error::Offline) {
            return Err(error);
        }
        if let Some(socket) = self.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        self.disconnected = error == Error::Disconnected;
        if self.state.online {
            let generation = self.state.generation.wrapping_sub(self.generation_offset).wrapping_add(1);
            self.notify(Op::State { generation, online: false }, wake)?;
        }
        for (_, pending) in self.pending.drain() {
            Answer::finish(pending.answer, Err(error), wake);
        }
        self.bindings.retain(|_, binding| {
            if binding.bound.is_none() && binding.size == 0 {
                binding.finish(Err(error), &mut self.ready, wake);
            } else if matches!(binding.bound, Some(Ok(_))) {
                // 保留已确认的读通道及其长度，旧 daemon 的句柄只能用于旧连接。
                binding.bound = None;
            }
            !binding.users.is_empty()
        });
        let (tx, rx) = mpsc::sync_channel(CONTROL_LIMIT + 1);
        self.tx = Some(tx);
        self.issue(Op::OpenUid(&uid), Weak::new())?;
        Ok(rx)
    }

    fn stop(weak: &Weak<Mutex<Self>>, error: Error) {
        let Some(shared) = weak.upgrade() else { return };
        let mut wake = Vec::new();
        let mut session = shared.lock().unwrap();
        if session.error.is_some() {
            return;
        }
        session.error = Some(error);
        session.tx = None;
        wake.extend(session.ready.waker.take());
        if let Some(socket) = session.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        for (_, pending) in session.pending.drain() {
            Answer::finish(pending.answer, Err(error), &mut wake);
        }
        for answer in session.waiters.drain(..) {
            Answer::finish(answer, Err(error), &mut wake);
        }
        let Session { bindings, ready, .. } = &mut *session;
        for binding in bindings.values_mut() {
            // 订阅 ACK 和损坏的首帧可能连续到达。保留已完成的申请结果。
            binding.finish(binding.bound.unwrap_or(Err(error)), ready, &mut wake);
        }
        wake.extend(session.event_waker.take());
        drop(session);
        for waker in wake {
            waker.wake();
        }
    }

    pub fn state(&self) -> Result<State> {
        self.error.map_or(Ok(self.state), Err)
    }

    pub fn generation(&self) -> Result<u32> {
        let state = self.state()?;
        if self.disconnected {
            return Err(Error::Disconnected);
        }
        if !state.online {
            return Err(Error::Offline);
        }
        Ok(state.generation)
    }

    pub fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize>> {
        if !self.events.is_empty() {
            return Poll::Ready(Ok(0));
        }
        self.state()?;
        if let Some(&id) = self.ready.readers.front() {
            return Poll::Ready(Ok(id));
        }
        self.ready.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    pub fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Result<Event>> {
        if let Some(event) = self.events.pop_front() {
            return Poll::Ready(Ok(event));
        }
        self.state()?;
        self.event_waker = Some(cx.waker().clone());
        Poll::Pending
    }

    pub fn take_rx_failures(&mut self, generation: u32) -> Vec<RxFailure> {
        let count = self.rx_failures.iter().take_while(|f| f.generation <= generation).count();
        self.rx_failures.drain(..count).collect()
    }

    fn issue(&mut self, op: Op<'_>, answer: Weak<Mutex<Answer>>) -> Result<u32> {
        if self.uid.is_some() && !matches!(op, Op::OpenUid(_) | Op::Close(_)) {
            self.generation()?;
        } else {
            self.state()?;
        }
        loop {
            self.next_request = self.next_request.wrapping_add(1).max(1);
            if !self.pending.contains_key(&self.next_request)
                && !self.bindings.contains_key(&self.next_request)
            {
                break;
            }
        }
        let request = self.next_request;
        let pending = self.enqueue(Frame { request, op }, answer)?;
        self.pending.insert(request, pending);
        Ok(request)
    }

    fn enqueue(&self, frame: Frame<'_>, answer: Weak<Mutex<Answer>>) -> Result<Pending> {
        if self.pending.len() >= CONTROL_LIMIT {
            return Err(Error::Limit);
        }
        let bytes = frame.encode().map_err(|_| Error::Protocol)?;
        let opcode = bytes[5] | 0x80;
        self.tx.as_ref().unwrap().try_send(bytes).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => Error::Limit,
            mpsc::TrySendError::Disconnected(_) => Error::Disconnected,
        })?;
        Ok(Pending { opcode, answer })
    }

    pub async fn call(shared: &Shared, op: Op<'_>) -> Result<Reply> {
        let answer = Arc::default();
        shared.lock().unwrap().issue(op, Arc::downgrade(&answer))?;
        wait(answer).await
    }

    fn dispatch(&mut self, frame: Frame<'_>, opcode: u8, wake: &mut Vec<Waker>) -> Result<()> {
        let Frame { request, op } = frame;
        if request == 0 {
            return self.notify(op, wake);
        }
        if self.pending.get(&request).is_none_or(|p| p.opcode != opcode) {
            return Err(Error::Protocol);
        }
        if let Some(binding) = self.bindings.get_mut(&request) {
            self.pending.remove(&request);
            let restoring = binding.size != 0;
            let bound = match op {
                Op::Subscribed { handle, size } | Op::Observed { handle, size }
                | Op::Acquired { handle, size } if handle != 0 && size != 0 => {
                    if restoring && !binding.follow_size && binding.size != usize::from(size) {
                        binding.finish(Err(Error::Invalidated), &mut self.ready, wake);
                        if binding.users.is_empty() {
                            self.bindings.remove(&request);
                        }
                        self.issue(Op::Close(handle), Weak::new())?;
                        return Ok(());
                    }
                    binding.size = usize::from(size);
                    Ok(handle)
                }
                Op::SubscribeError(ipc::OFFLINE) | Op::ObserveError(ipc::OFFLINE) if restoring => {
                    return Err(Error::Offline);
                }
                Op::SubscribeError(ipc::NOT_FOUND) | Op::ObserveError(ipc::NOT_FOUND) if restoring => {
                    if binding.users.is_empty() {
                        self.bindings.remove(&request);
                    } else {
                        for user in binding.users.values_mut() {
                            wake.extend(user.waker.take());
                        }
                        self.schedule_retry();
                    }
                    return Ok(());
                }
                Op::SubscribeError(_) | Op::ObserveError(_) if restoring => Err(Error::Invalidated),
                Op::SubscribeError(s) | Op::ObserveError(s) | Op::AcquireError(s) => Err(status(s)),
                _ => return Err(Error::Protocol),
            };
            binding.finish(bound, &mut self.ready, wake);
            if binding.users.is_empty() {
                self.release(request, Weak::new())?;
            }
            return Ok(());
        }

        let reply = match op {
            Op::Listed(body) => {
                let devices = ipc::devices(body).map_err(|_| Error::Protocol)?;
                Ok(Reply::Devices(devices.into_iter().map(|d| Device {
                    uid: *d.uid, name: d.name.into(), online: d.online, transport: d.transport,
                }).collect()))
            }
            Op::Opened { uid, generation } if self.uid.is_some() => {
                if self.uid != Some(*uid) {
                    return Err(Error::Protocol);
                }
                self.pending.remove(&request);
                self.disconnected = false;
                // 新 daemon 可以从 1 重新计数。保持 SDK 会话号连续，避免复用旧字段表。
                self.generation_offset = self.state.generation.wrapping_sub(generation);
                return self.notify(Op::State { generation, online: true }, wake);
            }
            Op::Opened { uid, generation } => {
                self.uid = Some(*uid);
                self.state = State { generation, online: true };
                Ok(Reply::Opened(*uid))
            }
            Op::OpenError(ipc::OFFLINE | ipc::NOT_FOUND) if self.uid.is_some() => {
                self.disconnected = false;
                Err(Error::Offline)
            }
            Op::OpenError(s) if self.uid.is_some() => return Err(status(s)),
            Op::ChannelInfo { generation, id, size } => Ok(Reply::Channel {
                generation: generation.wrapping_add(self.generation_offset), id, size,
            }),
            Op::Entry { dir, id, size, name } => {
                Ok(Reply::Entry(dir, Channel { id, size, name: name.into() }))
            }
            Op::Field(body) => Ok(Reply::Field(body.to_vec())),
            Op::Counters { device, queue_drop, latest_overwrite, write_failed } => Ok(Reply::Stats(Stats {
                device: DeviceStats::decode(device).map_err(|_| Error::Protocol)?,
                queue_drop, latest_overwrite, write_failed,
            })),
            Op::Written => Ok(Reply::Written(request)),
            Op::Closed => Ok(Reply::Closed),
            Op::ListError(s) | Op::OpenError(s) | Op::ChannelError(s) | Op::CatalogError(s)
            | Op::SchemaError(s) | Op::StatsError(s) | Op::WriteError(s) | Op::CloseError(s) => {
                Err(status(s))
            }
            _ => return Err(Error::Protocol),
        };
        Answer::finish(self.pending.remove(&request).unwrap().answer, reply, wake);
        Ok(())
    }

    fn notify(&mut self, op: Op<'_>, wake: &mut Vec<Waker>) -> Result<()> {
        let event = match op {
            Op::Data { handle, generation, host_mono_ns, data } => {
                let generation = generation.wrapping_add(self.generation_offset);
                if self.state.online && self.state.generation == generation {
                    for binding in self.bindings.values_mut() {
                        if binding.bound == Some(Ok(handle)) {
                            let valid = match binding.role {
                                Role::Bytes => data.len() <= binding.size,
                                Role::Writer | Role::ByteWriter => false,
                                _ => data.len() == binding.size,
                            };
                            if !valid {
                                return Err(Error::Protocol);
                            }
                            binding.deliver(generation, host_mono_ns, data, &mut self.ready, wake);
                            break;
                        }
                    }
                }
                return Ok(());
            }
            Op::State { generation, online } => {
                let generation = generation.wrapping_add(self.generation_offset);
                self.state = State { generation, online };
                self.retry_at = None;
                if online {
                    self.restore()?;
                    self.wake_waiters(wake);
                } else {
                    for binding in self.bindings.values_mut() {
                        // 尚未确认的 ACQUIRE 仍要接收对应的回复。
                        if binding.role.writer() && matches!(binding.bound, Some(Ok(_))) {
                            binding.finish(Err(Error::Offline), &mut self.ready, wake);
                        } else if binding.role != Role::Recorder {
                            for (&id, user) in &mut binding.users {
                                if user.watched && !user.queue.is_empty() {
                                    self.ready.remove(id);
                                }
                                user.discard();
                            }
                        }
                    }
                }
                Event::State(self.state)
            }
            Op::Invalidated(handle) => {
                for binding in self.bindings.values_mut() {
                    if !binding.role.writer() && binding.bound == Some(Ok(handle)) {
                        // daemon 只报告旧句柄失效。重新按名称申请才能区分迟到和尺寸变化。
                        binding.bound = None;
                        self.schedule_retry();
                        break;
                    }
                }
                return Ok(());
            }
            Op::WriteFailed { generation, request, handle } => {
                Event::WriteFailed { generation: generation.wrapping_add(self.generation_offset), request, handle }
            }
            Op::RxFailed { generation, handle, queued_ns, failed_ns, request, writer } => {
                let generation = generation.wrapping_add(self.generation_offset);
                let Some(binding) = self.bindings.values().find(|b| {
                    b.role == Role::Recorder && b.bound == Some(Ok(handle))
                }) else { return Ok(()) };
                if !self.state.online || generation != self.state.generation || queued_ns > failed_ns {
                    return Err(Error::Protocol);
                }
                if self.rx_failures.len() >= CONTROL_LIMIT {
                    return Err(Error::Limit);
                }
                self.rx_failures.push_back(RxFailure {
                    generation, name: binding.name.clone(), queued_ns, failed_ns, request, writer,
                });
                return Ok(());
            }
            _ => return Err(Error::Protocol),
        };
        if self.events.len() >= CONTROL_LIMIT {
            return Err(Error::Limit);
        }
        self.events.push_back(event);
        wake.extend(self.event_waker.take());
        wake.extend(self.ready.waker.take());
        Ok(())
    }

    fn release(&mut self, key: u32, answer: Weak<Mutex<Answer>>) -> Result<bool> {
        let binding = &self.bindings[&key];
        if !binding.users.is_empty() || self.pending.contains_key(&key) {
            return Ok(false);
        }
        let binding = self.bindings.remove(&key).unwrap();
        if self.error.is_none() && let Some(Ok(handle)) = binding.bound {
            if let Err(error) = self.issue(Op::Close(handle), answer) {
                // 释放无法排队时断开连接，避免 Writer 永远留在 daemon。
                if let Some(socket) = &self.socket {
                    let _ = socket.shutdown(Shutdown::Both);
                }
                return Err(error);
            }
            return Ok(true);
        }
        Ok(false)
    }
}

fn status(code: u16) -> Error {
    if code == ipc::OFFLINE { Error::Offline } else { Error::Status(code) }
}

pub(super) struct Handle {
    session: Shared,
    key: u32,
    user: usize,
}

impl Handle {
    pub async fn bytes(session: &Shared, role: Role) -> Result<Self> {
        match Self::open(session, role, "", Mode::Queue, None, 0).await {
            Err(Error::Status(ipc::INVALID)) => Err(Error::RawUnsupported),
            Err(Error::Status(ipc::NOT_FOUND)) if role == Role::ByteWriter => Err(Error::NoReceiver),
            result => result,
        }
    }

    pub async fn bind(
        session: &Shared, role: Role, name: &str, mode: Mode, expected: usize,
    ) -> Result<Self> {
        Self::open(session, role, name, mode, Some(expected), usize::from(mode == Mode::Latest)).await
    }

    pub async fn follow(session: &Shared, dir: super::Direction, name: &str) -> Result<Self> {
        Self::open(session, Role::reader(dir), name, Mode::Queue, None, 0).await
    }

    pub async fn subscribe(
        session: &Shared, role: Role, name: &str, expected: usize, depth: usize,
    ) -> Result<Self> {
        if depth == 0 || expected == 0 || expected > u16::MAX as usize {
            return Err(Error::Status(ipc::INVALID));
        }
        if depth > DATA_BUDGET / (size_of::<Packet>() + expected) {
            return Err(Error::Limit);
        }
        // 同一 IPC 订阅可服务多种深度，在本地为各读者独立保留历史。
        Self::open(session, role, name, Mode::Queue, Some(expected), depth).await
    }

    async fn open(
        session: &Shared, role: Role, name: &str, mode: Mode, expected: Option<usize>, depth: usize,
    ) -> Result<Self> {
        let (handle, generation) = {
            let mut s = session.lock().unwrap();
            let generation = s.generation()?;
            let existing = s.bindings.iter().find(|(_, b)| {
                b.role == role && b.name == name && !matches!(b.bound, Some(Err(_)))
            });
            let key = if let Some((&key, binding)) = existing {
                if binding.mode != mode || binding.follow_size != expected.is_none() {
                    return Err(Error::Status(ipc::BUSY));
                }
                // 新读者可能刚查到通道，不能复用上一次重试的 NOT_FOUND。
                if binding.bound.is_none() && !s.pending.contains_key(&key) {
                    let op = role.bind(name, mode);
                    let pending = s.enqueue(Frame { request: key, op }, Weak::new())?;
                    s.pending.insert(key, pending);
                }
                key
            } else {
                let key = s.issue(role.bind(name, mode), Weak::new())?;
                s.bindings.insert(key, Binding {
                    role, name: name.into(), mode, follow_size: expected.is_none(),
                    size: 0, bound: None, users: HashMap::new(),
                });
                key
            };
            s.next_user += 1;
            let user = s.next_user;
            s.bindings.get_mut(&key).unwrap().users.insert(user, User { depth, ..User::default() });
            (Self { session: session.clone(), key, user }, generation)
        };
        let actual = poll_fn(|cx| {
            let mut s = session.lock().unwrap();
            if role.writer() && s.generation()? != generation {
                return Poll::Ready(Err(Error::Offline));
            }
            let pending = s.pending.contains_key(&handle.key);
            let binding = s.bindings.get_mut(&handle.key).unwrap();
            if let Some(result) = binding.bound {
                return Poll::Ready(result.map(|_| binding.size));
            }
            if binding.size != 0 && !pending {
                return Poll::Ready(Err(Error::Status(ipc::NOT_FOUND)));
            }
            binding.users.get_mut(&handle.user).unwrap().waker = Some(cx.waker().clone());
            Poll::Pending
        }).await?;
        if let Some(expected) = expected && expected != actual {
            return Err(Error::Size { expected, actual });
        }
        Ok(handle)
    }

    pub fn watch(&mut self) -> usize {
        let mut s = self.session.lock().unwrap();
        let binding = s.bindings.get_mut(&self.key).unwrap();
        let user = binding.users.get_mut(&self.user).unwrap();
        if user.watched {
            return self.user;
        }
        user.watched = true;
        if !user.queue.is_empty() || matches!(binding.bound, Some(Err(_))) {
            s.ready.readers.push_back(self.user);
            let wake = s.ready.waker.take();
            drop(s);
            if let Some(waker) = wake {
                waker.wake();
            }
        }
        self.user
    }

    pub fn poll_sample(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Packet>>> {
        let mut s = self.session.lock().unwrap();
        s.state()?;
        let Session { bindings, ready, .. } = &mut *s;
        let binding = bindings.get_mut(&self.key).unwrap();
        let user = binding.users.get_mut(&self.user).unwrap();
        if let Some(Err(error)) = binding.bound {
            if user.watched {
                ready.remove(self.user);
            }
            return Poll::Ready(if error == Error::Invalidated { Ok(None) } else { Err(error) });
        }
        if let Some(sample) = user.queue.pop_front() {
            ready.consumed(self.user, user);
            return Poll::Ready(Ok(Some(sample)));
        }
        user.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    pub fn skipped(&self) -> u64 {
        self.session.lock().unwrap().bindings[&self.key].users[&self.user].skipped
    }

    pub fn is_invalidated(&self) -> bool {
        let session = self.session.lock().unwrap();
        matches!(session.bindings[&self.key].bound, Some(Err(Error::Invalidated)))
    }

    pub fn take_recorded(&mut self, generation: u32) -> Option<Packet> {
        let mut s = self.session.lock().unwrap();
        let Session { bindings, ready, .. } = &mut *s;
        let binding = bindings.get_mut(&self.key).unwrap();
        let user = binding.users.get_mut(&self.user).unwrap();
        if binding.role == Role::Recorder && user.queue.front()?.generation == generation {
            let sample = user.queue.pop_front();
            ready.consumed(self.user, user);
            return sample;
        }
        None
    }

    pub fn generation(&self) -> Result<u32> {
        self.session.lock().unwrap().generation()
    }

    pub async fn write(&mut self, data: &[u8], expected: u32) -> Result<u32> {
        // 只在用户提交新指令时重新申请写权。已提交的 WRITE 永远不重试。
        let answer = Arc::default();
        let mut renewed = None;
        loop {
            let name = {
                let mut s = self.session.lock().unwrap();
                if s.generation()? != expected {
                    return Err(Error::Status(ipc::STALE));
                }
                let writer = renewed.as_ref().unwrap_or(self);
                let binding = &s.bindings[&writer.key];
                match binding.bound.ok_or(Error::Offline)? {
                    Ok(handle) => {
                        if binding.role == Role::ByteWriter && data.len() > binding.size {
                            return Err(Error::Size { expected: binding.size, actual: data.len() });
                        }
                        let generation = expected.wrapping_sub(s.generation_offset);
                        s.issue(Op::Write { generation, handle, data }, Arc::downgrade(&answer))?;
                        break;
                    }
                    Err(Error::Offline) if binding.role == Role::Writer && renewed.is_none() => binding.name.clone(),
                    Err(error) => return Err(error),
                }
            };
            renewed = Some(Self::bind(&self.session, Role::Writer, &name, Mode::Queue, data.len()).await?);
        }
        if let Some(writer) = renewed {
            *self = writer;
        }
        match wait(answer).await? {
            Reply::Written(request) => Ok(request),
            _ => Err(Error::Protocol),
        }
    }

    fn release(&mut self, answer: Weak<Mutex<Answer>>) -> Result<bool> {
        if self.key == 0 {
            return Ok(false);
        }
        let mut s = self.session.lock().unwrap();
        let key = std::mem::take(&mut self.key);
        if s.bindings.get_mut(&key).unwrap().users.remove(&self.user).unwrap().watched {
            s.ready.remove(self.user);
        }
        s.release(key, answer)
    }

    pub async fn close(mut self) -> Result<()> {
        let answer = Arc::default();
        if self.release(Arc::downgrade(&answer))? && !matches!(wait(answer).await?, Reply::Closed) {
            return Err(Error::Protocol);
        }
        Ok(())
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.release(Weak::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected() -> (Shared, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::sync_channel(4);
        let shared = Session::new(tx);
        shared.lock().unwrap().state = State { generation: 1, online: true };
        (shared, rx)
    }

    fn deliver(shared: &Shared, request: u32, op: Op<'_>) {
        let frame = Frame { request, op };
        let opcode = frame.encode().unwrap()[5];
        shared.lock().unwrap().dispatch(frame, opcode, &mut Vec::new()).unwrap();
    }

    #[test]
    fn raw_write_keeps_immediate_replies_in_order() {
        let (shared, rx) = connected();
        let board = crate::trobot::Board { session: shared.clone(), uid: [0; 12], bytes: Mutex::default() };
        let mut cx = Context::from_waker(Waker::noop());
        let mut write = Box::pin(board.write(&[0, 255]));
        let mut next = |expected| {
            assert!(write.as_mut().poll(&mut cx).is_pending());
            let bytes = rx.try_recv().unwrap();
            let frame = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
            assert_eq!(frame.op, expected);
            frame.request
        };
        deliver(&shared, next(Op::SubscribeBytes), Op::Subscribed { handle: 7, size: 480 });
        deliver(&shared, next(Op::AcquireBytes), Op::Acquired { handle: 8, size: 480 });
        let request = next(Op::Write { generation: 1, handle: 8, data: &[0, 255] });
        deliver(&shared, request, Op::Written);
        for data in [&[0][..], &[1, 0, 2][..]] {
            deliver(&shared, 0, Op::Data { generation: 1, handle: 7, host_mono_ns: 1, data });
        }
        deliver(&shared, next(Op::StatsAfter(u64::MAX)), Op::Counters {
            device: &[0; 32], queue_drop: 0, latest_overwrite: 0, write_failed: 0,
        });
        deliver(&shared, next(Op::Close(8)), Op::Closed);
        assert_eq!(write.as_mut().poll(&mut cx), Poll::Ready(Ok(request)));
        for expected in [&[0][..], &[1, 0, 2][..]] {
            let Poll::Ready(Ok(data)) = Box::pin(board.read()).as_mut().poll(&mut cx) else { panic!() };
            assert_eq!(&*data, expected);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cancelled_acquire_still_consumes_reply_after_offline() {
        let (shared, rx) = connected();
        let mut writer = Box::pin(Handle::bind(&shared, Role::Writer, "cmd", Mode::Queue, 12));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(writer.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let frame = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(frame.op, Op::Acquire("cmd"));
        deliver(&shared, 0, Op::State { generation: 2, online: false });
        drop(writer);
        deliver(&shared, frame.request, Op::AcquireError(ipc::OFFLINE));
        let session = shared.lock().unwrap();
        assert!(session.pending.is_empty() && session.bindings.is_empty());
    }

    #[test]
    fn recorder_keeps_failed_write_across_offline_and_rebind() {
        let (shared, rx) = connected();
        let mut bind = Box::pin(Handle::bind(&shared, Role::Recorder, "cmd", Mode::Queue, 1));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(bind.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let frame = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(frame.op, Op::RecordRx("cmd"));
        deliver(&shared, frame.request, Op::Observed { handle: 7, size: 1 });
        let Poll::Ready(Ok(mut reader)) = bind.as_mut().poll(&mut cx) else { panic!() };
        deliver(&shared, 0, Op::Data { generation: 1, handle: 7, host_mono_ns: 12, data: &[42] });
        deliver(&shared, 0, Op::RxFailed {
            generation: 1, handle: 7, queued_ns: 12, failed_ns: 15, request: 5, writer: 2,
        });
        deliver(&shared, 0, Op::State { generation: 2, online: false });
        deliver(&shared, 0, Op::State { generation: 2, online: true });
        deliver(&shared, 0, Op::Data { generation: 2, handle: 7, host_mono_ns: 20, data: &[43] });

        let old = reader.take_recorded(1).unwrap();
        assert_eq!(&*old.data, &[42]);
        assert!(reader.take_recorded(1).is_none());
        let failures = shared.lock().unwrap().take_rx_failures(1);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].queued_ns, old.host_mono_ns);
        assert_eq!(failures[0].name, "cmd");
        assert_eq!(&*reader.take_recorded(2).unwrap().data, &[43]);
    }

    #[test]
    fn reconnect_counts_only_unread_samples_and_rejects_wrong_size() {
        for mode in [Mode::Queue, Mode::Latest] {
            let (shared, rx) = connected();
            let mut bind = Box::pin(Handle::bind(&shared, Role::Tx, "drive", mode, 1));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(bind.as_mut().poll(&mut cx).is_pending());
            let bytes = rx.try_recv().unwrap();
            let request = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap().request;
            deliver(&shared, request, Op::Subscribed { handle: 7, size: 1 });
            let Poll::Ready(Ok(mut reader)) = bind.as_mut().poll(&mut cx) else { panic!() };
            for host_mono_ns in 1..=2 {
                deliver(&shared, 0, Op::Data { generation: 1, handle: 7, host_mono_ns, data: &[1] });
            }
            deliver(&shared, 0, Op::State { generation: 2, online: false });
            assert!(reader.poll_sample(&mut cx).is_pending());
            deliver(&shared, 0, Op::State { generation: 2, online: true });
            deliver(&shared, 0, Op::Data { generation: 2, handle: 7, host_mono_ns: 3, data: &[2] });
            let Poll::Ready(Ok(Some(sample))) = reader.poll_sample(&mut cx) else { panic!() };
            assert_eq!(sample.generation, 2);
            assert_eq!(reader.skipped(), 2);

            let op = Op::Data { generation: 2, handle: 7, host_mono_ns: 4, data: &[3, 4] };
            assert_eq!(shared.lock().unwrap().notify(op, &mut Vec::new()), Err(Error::Protocol));
        }
    }

    #[test]
    fn daemon_unreachable_and_board_offline_have_distinct_errors() {
        let (shared, _rx) = connected();
        shared.lock().unwrap().uid = Some([42; 12]);
        let mut cx = Context::from_waker(Waker::noop());
        let mut stats = Box::pin(Session::call(&shared, Op::Stats));
        assert!(stats.as_mut().poll(&mut cx).is_pending());

        let next = shared.lock().unwrap().reconnect(Error::Disconnected, &mut Vec::new()).unwrap();
        assert!(matches!(stats.as_mut().poll(&mut cx), Poll::Ready(Err(Error::Disconnected))));
        assert_eq!(shared.lock().unwrap().generation(), Err(Error::Disconnected));
        let mut query = Box::pin(Session::call(&shared, Op::Stats));
        assert!(matches!(query.as_mut().poll(&mut cx), Poll::Ready(Err(Error::Disconnected))));

        let bytes = next.try_recv().unwrap();
        let open = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        deliver(&shared, open.request, Op::OpenError(ipc::NOT_FOUND));
        let mut s = shared.lock().unwrap();
        assert_eq!(s.generation(), Err(Error::Offline));
        assert_eq!(s.issue(Op::Stats, Weak::new()), Err(Error::Offline));
        assert!(s.pending.is_empty());
    }

    #[test]
    fn missing_channel_recovers_both_readers_without_a_second_online_event() {
        let (shared, rx) = connected();
        let mut cx = Context::from_waker(Waker::noop());
        let mut bind = Box::pin(Handle::subscribe(&shared, Role::Tx, "drive", 1, 2));
        assert!(bind.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let key = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap().request;
        deliver(&shared, key, Op::Subscribed { handle: 7, size: 1 });
        let Poll::Ready(Ok(mut first)) = bind.as_mut().poll(&mut cx) else { panic!() };
        let mut second = crate::trobot::block_on(Handle::subscribe(&shared, Role::Tx, "drive", 1, 1)).unwrap();
        let watch = second.watch();
        deliver(&shared, 0, Op::State { generation: 2, online: false });
        deliver(&shared, 0, Op::Invalidated(7));
        assert!(rx.try_recv().is_err());
        deliver(&shared, 0, Op::State { generation: 2, online: true });
        let bytes = rx.try_recv().unwrap();
        let sub = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(sub.op, Op::Subscribe { name: "drive", mode: Mode::Queue });
        deliver(&shared, sub.request, Op::SubscribeError(ipc::NOT_FOUND));
        assert!(first.poll_sample(&mut cx).is_pending());
        let mut s = shared.lock().unwrap();
        assert!(s.ready.readers.is_empty());
        assert!(s.retry_at.is_some());
        s.restore().unwrap();
        drop(s);
        let bytes = rx.try_iter().find(|bytes| !bytes.is_empty()).unwrap();
        let sub = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        deliver(&shared, sub.request, Op::Subscribed { handle: 9, size: 1 });
        deliver(&shared, 0, Op::Data { generation: 2, handle: 9, host_mono_ns: 1, data: &[42] });
        assert_eq!(shared.lock().unwrap().ready.readers.front(), Some(&watch));
        for reader in [&mut first, &mut second] {
            let Poll::Ready(Ok(Some(sample))) = reader.poll_sample(&mut cx) else { panic!() };
            assert_eq!(&*sample.data, &[42]);
        }
    }

    #[test]
    fn daemon_restart_reopens_uid_and_checks_the_new_subscription() {
        let (shared, rx) = connected();
        let uid = [42; 12];
        shared.lock().unwrap().uid = Some(uid);
        let mut cx = Context::from_waker(Waker::noop());
        let mut bind = Box::pin(Handle::bind(&shared, Role::Tx, "drive", Mode::Latest, 4));
        assert!(bind.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let request = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap().request;
        deliver(&shared, request, Op::Subscribed { handle: 7, size: 4 });
        let Poll::Ready(Ok(mut reader)) = bind.as_mut().poll(&mut cx) else { panic!() };

        for size in [4, 8] {
            let next = shared.lock().unwrap().reconnect(Error::Disconnected, &mut Vec::new()).unwrap();
            assert!(reader.poll_sample(&mut cx).is_pending());
            let bytes = next.try_recv().unwrap();
            let open = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
            assert_eq!(open.op, Op::OpenUid(&uid));
            deliver(&shared, open.request, Op::Opened { uid: &uid, generation: 1 });
            let bytes = next.try_recv().unwrap();
            let sub = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
            assert_eq!(sub.op, Op::Subscribe { name: "drive", mode: Mode::Latest });
            deliver(&shared, sub.request, Op::Subscribed { handle: 3, size });
            if size == 4 {
                deliver(&shared, 0, Op::Data {
                    generation: 1, handle: 3, host_mono_ns: 10, data: &[1, 2, 3, 4],
                });
                let Poll::Ready(Ok(Some(sample))) = reader.poll_sample(&mut cx) else { panic!() };
                assert_eq!(sample.generation, 2);
            } else {
                assert!(reader.is_invalidated());
                let bytes = next.try_recv().unwrap();
                assert_eq!(Frame::decode(&mut bytes.as_slice()).unwrap().unwrap().op, Op::Close(3));
            }
        }
    }

    #[test]
    fn connection_error_after_ack_reaches_the_reader() {
        let (shared, rx) = connected();
        let mut bind = Box::pin(Handle::bind(&shared, Role::Tx, "drive", Mode::Queue, 1));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(bind.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let request = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap().request;
        deliver(&shared, request, Op::Subscribed { handle: 7, size: 1 });
        Session::stop(&Arc::downgrade(&shared), Error::Protocol);

        let Poll::Ready(Ok(mut reader)) = bind.as_mut().poll(&mut cx) else { panic!() };
        assert!(matches!(reader.poll_sample(&mut cx), Poll::Ready(Err(Error::Protocol))));
        crate::trobot::block_on(reader.close()).unwrap();
    }

    #[test]
    fn readers_keep_independent_history_and_rotate_when_ready() {
        let (shared, rx) = connected();
        let mut cx = Context::from_waker(Waker::noop());
        let mut bind = Box::pin(Handle::subscribe(&shared, Role::Tx, "drive", 1, 2));
        assert!(bind.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let request = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap().request;
        deliver(&shared, request, Op::Subscribed { handle: 7, size: 1 });
        let Poll::Ready(Ok(mut history)) = bind.as_mut().poll(&mut cx) else { panic!() };
        let mut latest = crate::trobot::block_on(Handle::subscribe(&shared, Role::Tx, "drive", 1, 1)).unwrap();
        assert!(rx.try_recv().is_err());
        let ready = |cx: &mut Context<'_>| shared.lock().unwrap().poll_ready(cx);
        let first = history.watch();
        assert!(ready(&mut cx).is_pending());
        for i in 1..=3 {
            deliver(&shared, 0, Op::Data { generation: 1, handle: 7, host_mono_ns: i, data: &[1] });
        }
        let second = latest.watch();
        assert_eq!(ready(&mut cx), Poll::Ready(Ok(first)));
        let Poll::Ready(Ok(Some(frame))) = history.poll_sample(&mut cx) else { panic!() };
        assert_eq!((frame.host_mono_ns, history.skipped()), (2, 1));
        assert_eq!(ready(&mut cx), Poll::Ready(Ok(second)));
        let Poll::Ready(Ok(Some(frame))) = latest.poll_sample(&mut cx) else { panic!() };
        assert_eq!((frame.host_mono_ns, latest.skipped()), (3, 2));
        assert_eq!(ready(&mut cx), Poll::Ready(Ok(first)));
        drop(history);
        assert!(ready(&mut cx).is_pending());
        deliver(&shared, 0, Op::Data { generation: 1, handle: 7, host_mono_ns: 4, data: &[1] });
        deliver(&shared, 0, Op::State { generation: 2, online: false });
        assert_eq!(ready(&mut cx), Poll::Ready(Ok(0)));
        assert!(shared.lock().unwrap().poll_event(&mut cx).is_ready());
        assert!(ready(&mut cx).is_pending());
    }

    #[test]
    fn publisher_reacquires_only_for_a_fresh_command() {
        let (shared, rx) = connected();
        let mut cx = Context::from_waker(Waker::noop());
        let mut bind = Box::pin(Handle::bind(&shared, Role::Writer, "cmd", Mode::Queue, 1));
        assert!(bind.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let request = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap().request;
        deliver(&shared, request, Op::Acquired { handle: 7, size: 1 });
        let Poll::Ready(Ok(mut writer)) = bind.as_mut().poll(&mut cx) else { panic!() };
        deliver(&shared, 0, Op::State { generation: 2, online: false });
        deliver(&shared, 0, Op::State { generation: 2, online: true });
        assert_eq!(crate::trobot::block_on(writer.write(&[1], 1)), Err(Error::Status(ipc::STALE)));
        assert!(rx.try_recv().is_err());
        let mut write = Box::pin(writer.write(&[2], 2));
        assert!(write.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let frame = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(frame.op, Op::Acquire("cmd"));
        deliver(&shared, frame.request, Op::Acquired { handle: 8, size: 1 });
        assert!(write.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let frame = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(frame.op, Op::Write { generation: 2, handle: 8, data: &[2] });
        deliver(&shared, frame.request, Op::Written);
        assert_eq!(write.as_mut().poll(&mut cx), Poll::Ready(Ok(frame.request)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn shared_subscription_keeps_first_sample_until_both_readers_run() {
        let (shared, rx) = connected();
        let mut a = Box::pin(Handle::bind(&shared, Role::Tx, "drive", Mode::Queue, 4));
        let mut b = Box::pin(Handle::bind(&shared, Role::Tx, "drive", Mode::Queue, 4));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(a.as_mut().poll(&mut cx).is_pending());
        assert!(b.as_mut().poll(&mut cx).is_pending());
        let bytes = rx.try_recv().unwrap();
        let frame = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(frame.op, Op::Subscribe { name: "drive", mode: Mode::Queue });
        deliver(&shared, frame.request, Op::Subscribed { handle: 7, size: 4 });
        deliver(&shared, 0, Op::Data {
            generation: 1, handle: 7, host_mono_ns: 12, data: &[1, 2, 3, 4],
        });
        for mut future in [a, b] {
            assert!(rx.try_recv().is_err());
            let Poll::Ready(Ok(mut reader)) = future.as_mut().poll(&mut cx) else { panic!() };
            let Poll::Ready(Ok(Some(sample))) = reader.poll_sample(&mut cx) else { panic!() };
            assert_eq!((sample.host_mono_ns, &*sample.data), (12, [1, 2, 3, 4].as_slice()));
        }
        let bytes = rx.try_recv().unwrap();
        let frame = Frame::decode(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(frame.op, Op::Close(7));
        assert!(rx.try_recv().is_err());
    }
}
