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

const DATA_BUDGET: usize = 256 * 1024;
const CONTROL_LIMIT: usize = 256;

type Packet = Sample<Arc<[u8]>>;
pub(super) type Shared = Arc<Mutex<Session>>;

pub(super) enum Reply {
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

impl Pending {
    fn finish(self, result: Result<Reply>, wake: &mut Vec<Waker>) {
        if let Some(answer) = self.answer.upgrade() {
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
}

#[derive(Default)]
struct User {
    queue: VecDeque<Packet>,
    skipped: u64,
    waker: Option<Waker>,
}

impl User {
    fn discard(&mut self) {
        self.skipped += self.queue.len() as u64;
        self.queue.clear();
    }
}

struct Binding {
    role: Role,
    name: String,
    mode: Mode,
    bound: Option<Result<(u32, usize)>>,
    users: HashMap<usize, User>,
}

impl Binding {
    fn finish(&mut self, result: Result<(u32, usize)>, wake: &mut Vec<Waker>) {
        self.bound = Some(result);
        for user in self.users.values_mut() {
            if self.role != Role::Recorder {
                user.discard();
            }
            wake.extend(user.waker.take());
        }
    }

    fn deliver(&mut self, generation: u32, host_mono_ns: u64, data: &[u8], wake: &mut Vec<Waker>) {
        let sample = Sample { generation, host_mono_ns, data: Arc::<[u8]>::from(data) };
        let limit = DATA_BUDGET / (size_of_val(&sample) + data.len());
        for user in self.users.values_mut() {
            if self.mode == Mode::Latest && !user.queue.is_empty() {
                user.discard();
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
    state: State,
    events: VecDeque<Event>,
    rx_failures: VecDeque<RxFailure>,
    event_waker: Option<Waker>,
    next_request: u32,
    next_user: usize,
    pending: HashMap<u32, Pending>,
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
        let (tx, rx) = mpsc::sync_channel(CONTROL_LIMIT);
        let session = Self::new(tx);
        // 工作线程只持弱引用，最后一个 Board 或句柄离开时立即关闭 socket。
        let weak = Arc::downgrade(&session);
        thread::Builder::new().spawn(move || {
            let result = UnixStream::connect(path).and_then(|socket| {
                let socket = Arc::new(socket);
                let Some(shared) = weak.upgrade() else { return Ok(()) };
                shared.lock().unwrap().socket = Some(socket.clone());
                drop(shared);

                let reader = socket.clone();
                let owner = weak.clone();
                thread::Builder::new().spawn(move || Self::read(&owner, &reader))?;
                // 记录连接错误后再关闭队列，首次请求才能收到原始 I/O 错误。
                for bytes in &rx {
                    (&*socket).write_all(&bytes)?;
                }
                Ok(())
            });
            if let Err(error) = result {
                Self::stop(&weak, Error::Io(error.kind()));
            }
        }).map_err(|e| Error::Io(e.kind()))?;
        Ok(session)
    }

    fn read(weak: &Weak<Mutex<Self>>, socket: &UnixStream) {
        let mut reader = BufReader::new(socket);
        let mut buf = Vec::new();
        let mut wake = Vec::new();
        let error = loop {
            let (frame, opcode) = match Frame::read_with_opcode(&mut reader, &mut buf) {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => break Error::Protocol,
                Err(_) => break Error::Disconnected,
            };
            let Some(shared) = weak.upgrade() else { return };
            let result = shared.lock().unwrap().dispatch(frame, opcode, &mut wake);
            for waker in wake.drain(..) {
                waker.wake();
            }
            if let Err(error) = result {
                break error;
            }
        };
        Self::stop(weak, error);
        if error == Error::Protocol {
            // shutdown 后只剩已到达的字节。丢弃它们，避免 Linux 在 close 时向对端发送 ECONNRESET。
            let _ = io::copy(&mut reader, &mut io::sink());
        }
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
        if let Some(socket) = session.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        for (_, pending) in session.pending.drain() {
            pending.finish(Err(error), &mut wake);
        }
        for binding in session.bindings.values_mut() {
            // 订阅 ACK 和损坏的首帧可能连续到达。保留已完成的申请结果。
            binding.finish(binding.bound.unwrap_or(Err(error)), &mut wake);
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
        self.state()?;
        if self.pending.len() >= CONTROL_LIMIT {
            return Err(Error::Limit);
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
        let bytes = Frame { request, op }.encode().map_err(|_| Error::Protocol)?;
        let opcode = bytes[5] | 0x80;
        self.tx.as_ref().unwrap().try_send(bytes).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => Error::Limit,
            mpsc::TrySendError::Disconnected(_) => Error::Disconnected,
        })?;
        self.pending.insert(request, Pending { opcode, answer });
        Ok(request)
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
            let bound = match op {
                Op::Subscribed { handle, size } | Op::Observed { handle, size }
                | Op::Acquired { handle, size } if handle != 0 && size != 0 => {
                    Ok((handle, usize::from(size)))
                }
                Op::SubscribeError(s) | Op::ObserveError(s) | Op::AcquireError(s) => Err(status(s)),
                _ => return Err(Error::Protocol),
            };
            self.pending.remove(&request);
            binding.finish(bound, wake);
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
            Op::Opened { uid, generation } => {
                self.state = State { generation, online: true };
                Ok(Reply::Opened(*uid))
            }
            Op::ChannelInfo { generation, id, size } => Ok(Reply::Channel { generation, id, size }),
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
        self.pending.remove(&request).unwrap().finish(reply, wake);
        Ok(())
    }

    fn notify(&mut self, op: Op<'_>, wake: &mut Vec<Waker>) -> Result<()> {
        let event = match op {
            Op::Data { handle, generation, host_mono_ns, data } => {
                if self.state.online && self.state.generation == generation {
                    for binding in self.bindings.values_mut() {
                        if let Some(Ok((id, size))) = binding.bound && id == handle {
                            if binding.role == Role::Writer || data.len() != size {
                                return Err(Error::Protocol);
                            }
                            binding.deliver(generation, host_mono_ns, data, wake);
                            break;
                        }
                    }
                }
                return Ok(());
            }
            Op::State { generation, online } => {
                self.state = State { generation, online };
                if !online {
                    for binding in self.bindings.values_mut() {
                        // 尚未确认的 ACQUIRE 仍要接收对应的回复。
                        if binding.role == Role::Writer && matches!(binding.bound, Some(Ok(_))) {
                            binding.finish(Err(Error::Offline), wake);
                        } else if binding.role != Role::Recorder {
                            for user in binding.users.values_mut() {
                                user.discard();
                            }
                        }
                    }
                }
                Event::State(self.state)
            }
            Op::Invalidated(handle) => {
                for binding in self.bindings.values_mut() {
                    if matches!(binding.bound, Some(Ok((h, _))) if h == handle) {
                        binding.finish(Err(Error::Invalidated), wake);
                        break;
                    }
                }
                return Ok(());
            }
            Op::WriteFailed { generation, request, handle } => {
                Event::WriteFailed { generation, request, handle }
            }
            Op::RxFailed { generation, handle, queued_ns, failed_ns, request, writer } => {
                let Some(binding) = self.bindings.values().find(|b| {
                    b.role == Role::Recorder && matches!(b.bound, Some(Ok((h, _))) if h == handle)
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
        Ok(())
    }

    fn release(&mut self, key: u32, answer: Weak<Mutex<Answer>>) -> Result<bool> {
        let binding = &self.bindings[&key];
        if !binding.users.is_empty() || binding.bound.is_none() {
            return Ok(false);
        }
        let binding = self.bindings.remove(&key).unwrap();
        if self.error.is_none() && let Some(Ok((handle, _))) = binding.bound {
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
    pub async fn bind(
        session: &Shared, role: Role, name: &str, mode: Mode, expected: usize,
    ) -> Result<Self> {
        let (handle, generation) = {
            let mut s = session.lock().unwrap();
            if !s.state()?.online {
                return Err(Error::Offline);
            }
            let existing = s.bindings.iter().find(|(_, b)| {
                b.role == role && b.name == name && !matches!(b.bound, Some(Err(_)))
            });
            let key = if let Some((&key, binding)) = existing {
                if binding.mode != mode {
                    return Err(Error::Status(ipc::BUSY));
                }
                key
            } else {
                let op = match role {
                    Role::Tx => Op::Subscribe { name, mode },
                    Role::Observer => Op::Observe { name, mode },
                    Role::Recorder => Op::RecordRx(name),
                    Role::Writer => Op::Acquire(name),
                };
                let key = s.issue(op, Weak::new())?;
                s.bindings.insert(key, Binding {
                    role, name: name.into(), mode, bound: None, users: HashMap::new(),
                });
                key
            };
            s.next_user += 1;
            let user = s.next_user;
            s.bindings.get_mut(&key).unwrap().users.insert(user, User::default());
            (Self { session: session.clone(), key, user }, s.state.generation)
        };
        let (_, actual) = poll_fn(|cx| {
            let mut s = session.lock().unwrap();
            if role == Role::Writer && s.state()?.generation != generation {
                return Poll::Ready(Err(Error::Offline));
            }
            let binding = s.bindings.get_mut(&handle.key).unwrap();
            if let Some(result) = binding.bound {
                return Poll::Ready(result);
            }
            binding.users.get_mut(&handle.user).unwrap().waker = Some(cx.waker().clone());
            Poll::Pending
        }).await?;
        if expected != actual {
            return Err(Error::Size { expected, actual });
        }
        Ok(handle)
    }

    pub fn poll_sample(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Packet>>> {
        let mut s = self.session.lock().unwrap();
        s.state()?;
        let binding = s.bindings.get_mut(&self.key).unwrap();
        match binding.bound.unwrap() {
            Err(Error::Invalidated) => return Poll::Ready(Ok(None)),
            Err(error) => return Poll::Ready(Err(error)),
            Ok(_) => {}
        }
        let user = binding.users.get_mut(&self.user).unwrap();
        if let Some(sample) = user.queue.pop_front() {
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
        let binding = s.bindings.get_mut(&self.key).unwrap();
        let user = binding.users.get_mut(&self.user).unwrap();
        if binding.role == Role::Recorder && user.queue.front()?.generation == generation {
            return user.queue.pop_front();
        }
        None
    }

    pub async fn write(&self, data: &[u8]) -> Result<u32> {
        let (generation, handle) = {
            let s = self.session.lock().unwrap();
            let (handle, _) = s.bindings[&self.key].bound.unwrap()?;
            (s.state.generation, handle)
        };
        let op = Op::Write { generation, handle, data };
        match Session::call(&self.session, op).await? {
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
        s.bindings.get_mut(&key).unwrap().users.remove(&self.user);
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
