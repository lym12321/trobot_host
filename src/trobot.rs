//! Linux 客户端。每次 open 建立一条连接，通道和请求共用该连接。
mod runtime;
mod session;

use crate::device::discovery::{Fields, Progress, Stats as DeviceStats};
use crate::ipc::{self, Operation as Op};
use session::{Handle, Reply, Role, Session, Shared};
use std::future::poll_fn;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

pub use crate::device::discovery::{Channel, Direction, Field, FieldType};
pub use crate::ipc::Mode;
pub use runtime::{block_on, block_on_until};

/// 与 daemon 样本时间戳使用同一个 CLOCK_MONOTONIC。
pub fn now_ns() -> u64 {
    use std::ffi::{c_int, c_long};
    const CLOCK_MONOTONIC: c_int = 1;
    unsafe extern "C" {
        fn clock_gettime(id: c_int, time: *mut [c_long; 2]) -> c_int;
    }
    let mut time = [0; 2];
    // Linux timespec 按秒、纳秒各存一个 long。
    let rc = unsafe { clock_gettime(CLOCK_MONOTONIC, &mut time) };
    assert_eq!(rc, 0);
    time[0] as u64 * 1_000_000_000 + time[1] as u64
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Io(std::io::ErrorKind),
    Status(u16),
    Protocol,
    Size { expected: usize, actual: usize },
    Offline,
    Invalidated,
    Disconnected,
    Limit,
    RawUnsupported,
    NoReceiver,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline => f.write_str("device offline"),
            Self::Disconnected => f.write_str("trobotd disconnected"),
            Self::RawUnsupported => f.write_str("raw messages require an updated trobotd and Bridge firmware"),
            Self::NoReceiver => f.write_str("board has no bridge::on_receive callback"),
            Self::Status(ipc::SIZE) => f.write_str("payload size is outside the link limit"),
            Self::Status(ipc::BUSY) => f.write_str("channel busy"),
            Self::Status(ipc::STALE) => f.write_str("device session changed"),
            Self::Status(ipc::AMBIGUOUS) => {
                f.write_str("ambiguous board name, use the UID from trobot list")
            }
            Self::Status(status) => write!(f, "trobotd status {status}"),
            Self::Io(kind) => write!(f, "cannot connect to trobotd: {kind}"),
            _ => write!(f, "{self:?}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug)]
pub struct Device {
    pub uid: [u8; 12],
    pub name: String,
    pub online: bool,
    pub transport: Option<&'static str>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub generation: u32,
    pub online: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    State(State),
    WriteFailed { generation: u32, request: u32, handle: u32 },
}

/// 录制连接观察到的写失败。用 generation 和 queued_ns 对应原始 RX 样本。
#[derive(Debug)]
pub struct RxFailure {
    pub generation: u32,
    pub name: String,
    pub queued_ns: u64,
    pub failed_ns: u64,
    pub request: u32,
    pub writer: u32,
}

#[derive(Debug)]
pub struct Stats {
    pub device: DeviceStats,
    pub queue_drop: u64,
    pub latest_overwrite: u64,
    pub write_failed: u64,
}

#[derive(Debug, Clone)]
pub struct Sample<T> {
    pub generation: u32,
    pub host_mono_ns: u64,
    pub data: T,
}

/// 精确的线格式字节数。多字节字段按小端读写，编解码在调用者所在任务执行。
pub trait Wire: Sized {
    const SIZE: usize;
    fn encode(&self, dst: &mut [u8]);
    fn decode(src: &[u8]) -> Result<Self>;
}

macro_rules! scalar_wire {
    ($($ty:ty),*) => {$(
        impl Wire for $ty {
            const SIZE: usize = size_of::<Self>();

            fn encode(&self, dst: &mut [u8]) {
                dst.copy_from_slice(&self.to_le_bytes());
            }

            fn decode(src: &[u8]) -> Result<Self> {
                let bytes = src.try_into().map_err(|_| Error::Size {
                    expected: Self::SIZE, actual: src.len(),
                })?;
                Ok(Self::from_le_bytes(bytes))
            }
        }
    )*};
}

scalar_wire!(u8, i8, u16, i16, u32, i32, u64, i64, f32, f64);

impl<T: Wire + Copy + Default, const N: usize> Wire for [T; N] {
    const SIZE: usize = T::SIZE * N;

    fn encode(&self, dst: &mut [u8]) {
        assert_eq!(dst.len(), Self::SIZE);
        for (i, item) in self.iter().enumerate() {
            item.encode(&mut dst[i * T::SIZE..(i + 1) * T::SIZE]);
        }
    }

    fn decode(src: &[u8]) -> Result<Self> {
        if src.len() != Self::SIZE {
            return Err(Error::Size { expected: Self::SIZE, actual: src.len() });
        }
        let mut items = [T::default(); N];
        for (i, item) in items.iter_mut().enumerate() {
            *item = T::decode(&src[i * T::SIZE..(i + 1) * T::SIZE])?;
        }
        Ok(items)
    }
}

/// 按声明顺序连续读写小端字段，忽略 Rust 结构体自身的填充。
#[macro_export]
macro_rules! wire {
    ($(#[$attr:meta])* $vis:vis struct $name:ident {
        $($field_vis:vis $field:ident: $ty:ty),+ $(,)?
    }) => {
        $(#[$attr])*
        $vis struct $name { $($field_vis $field: $ty),+ }

        impl $crate::trobot::Wire for $name {
            const SIZE: usize = 0 $(+ <$ty as $crate::trobot::Wire>::SIZE)+;

            fn encode(&self, dst: &mut [u8]) {
                let mut rest = dst;
                $(
                    let (chunk, tail) = rest.split_at_mut(<$ty as $crate::trobot::Wire>::SIZE);
                    <$ty as $crate::trobot::Wire>::encode(&self.$field, chunk);
                    rest = tail;
                )+
                assert!(rest.is_empty());
            }

            fn decode(src: &[u8]) -> $crate::trobot::Result<Self> {
                if src.len() != Self::SIZE {
                    return Err($crate::trobot::Error::Size { expected: Self::SIZE, actual: src.len() });
                }
                let mut rest = src;
                let data = Self {
                    $($field: {
                        let (chunk, tail) = rest.split_at(<$ty as $crate::trobot::Wire>::SIZE);
                        rest = tail;
                        <$ty as $crate::trobot::Wire>::decode(chunk)?
                    }),+
                };
                debug_assert!(rest.is_empty());
                Ok(data)
            }
        }
    };
}

pub use crate::wire;

pub struct Board {
    session: Shared,
    uid: [u8; 12],
    bytes: Mutex<Option<Handle>>,
}

pub async fn list() -> Result<Vec<Device>> {
    let session = Session::connect()?;
    devices(&session).await
}

async fn devices(session: &Shared) -> Result<Vec<Device>> {
    let reply = match Session::call(session, Op::ListTransports).await {
        Err(Error::Status(ipc::INVALID)) => Session::call(session, Op::List).await?,
        result => result?,
    };
    match reply {
        Reply::Devices(devices) => Ok(devices),
        _ => Err(Error::Protocol),
    }
}

/// 仅有一块板在线时，按本次枚举的 UID 打开。
pub async fn open_single() -> Result<Board> {
    let session = Session::connect()?;
    let mut online = devices(&session).await?.into_iter().filter(|dev| dev.online);
    let dev = online.next().ok_or(Error::Offline)?;
    if online.next().is_some() {
        return Err(Error::Status(ipc::AMBIGUOUS));
    }
    Board::open(session, Op::OpenUid(&dev.uid)).await
}

pub async fn open(name: &str) -> Result<Board> {
    Board::open(Session::connect()?, Op::OpenName(name)).await
}

pub async fn open_uid(uid: &[u8; 12]) -> Result<Board> {
    Board::open(Session::connect()?, Op::OpenUid(uid)).await
}

impl Board {
    async fn open(session: Shared, op: Op<'_>) -> Result<Self> {
        let Reply::Opened(uid) = Session::call(&session, op).await? else {
            return Err(Error::Protocol);
        };
        if matches!(op, Op::OpenUid(expected) if *expected != uid) {
            return Err(Error::Protocol);
        }
        Ok(Self { session, uid, bytes: Mutex::default() })
    }

    pub fn uid(&self) -> [u8; 12] {
        self.uid
    }

    pub fn state(&self) -> Result<State> {
        self.session.lock().unwrap().state()
    }

    /// 本地会话快照。服务断开返回 Disconnected，服务可达但设备离线返回 Offline。
    pub fn generation(&self) -> Result<u32> {
        self.session.lock().unwrap().generation()
    }

    /// 通过当前连接查询这块板的名称和传输方式。
    pub async fn device(&self) -> Result<Device> {
        devices(&self.session).await?.into_iter()
            .find(|dev| dev.uid == self.uid && dev.online).ok_or(Error::Offline)
    }

    /// 等待回调订阅或连接事件，0 表示有事件。每个 Board 由一个调用者分发。
    pub async fn ready(&self) -> Result<usize> {
        poll_fn(|cx| self.session.lock().unwrap().poll_ready(cx)).await
    }

    pub fn poll_event(&self, cx: &mut Context<'_>) -> Poll<Result<Event>> {
        self.session.lock().unwrap().poll_event(cx)
    }

    pub async fn event(&mut self) -> Result<Event> {
        poll_fn(|cx| self.poll_event(cx)).await
    }

    pub async fn channel(&self, dir: Direction, name: &str) -> Result<Channel> {
        let reply = Session::call(&self.session, Op::Channel { dir, name }).await?;
        match reply {
            Reply::Channel { generation, id, size } if self.generation()? == generation => {
                Ok(Channel { id, name: name.into(), size })
            }
            Reply::Channel { .. } => Err(Error::Offline),
            _ => Err(Error::Protocol),
        }
    }

    /// 等待原板上的同名通道。可取消，等待期间不订阅，也不消费连接事件。
    pub async fn wait_channel(&self, dir: Direction, name: &str) -> Result<Channel> {
        if !crate::valid_name(name) {
            return Err(Error::Status(ipc::INVALID));
        }
        loop {
            match self.channel(dir, name).await {
                Err(Error::Offline | Error::Disconnected | Error::Status(ipc::NOT_FOUND)) => {
                    Session::wait_retry(&self.session).await?;
                }
                result => return result,
            }
        }
    }

    pub async fn channels(&self, dir: Direction) -> Result<Vec<Channel>> {
        let generation = self.generation()?;
        let mut channels = Vec::new();
        for id in 1..=u16::MAX {
            match Session::call(&self.session, Op::Catalog { dir, id }).await {
                Ok(Reply::Entry(d, ch)) if d == dir && ch.id == id => channels.push(ch),
                Err(Error::Status(ipc::NOT_FOUND)) => break,
                Err(error) => return Err(error),
                _ => return Err(Error::Protocol),
            }
        }
        if self.generation()? != generation {
            return Err(Error::Offline);
        }
        Ok(channels)
    }

    /// 传入本轮目录中的通道。设备省略描述时返回空表。
    pub async fn schema(&self, dir: Direction, ch: &Channel) -> Result<Vec<Field>> {
        self.read_schema(dir, ch, |_| {}).await
    }

    /// 记录器按查询顺序保存原始 SCHEMA 响应体，仅在整张表校验通过后使用。
    pub async fn read_schema(
        &self, dir: Direction, ch: &Channel, mut on_field: impl FnMut(Vec<u8>),
    ) -> Result<Vec<Field>> {
        let generation = self.generation()?;
        let mut table = Fields::default();
        for index in 0..255 {
            let op = Op::Schema { dir, name: &ch.name, index };
            let reply = Session::call(&self.session, op).await;
            if self.generation()? != generation {
                return Err(Error::Offline);
            }
            match reply {
                Ok(Reply::Field(body)) => {
                    let fields = table.push(dir, ch, &body).map_err(|_| Error::Protocol)?;
                    on_field(body);
                    if let Progress::Ready(fields) = fields {
                        return Ok(fields);
                    }
                }
                Err(Error::Status(ipc::NO_SCHEMA)) if index == 0 => return Ok(Vec::new()),
                Err(error) => return Err(error),
                _ => return Err(Error::Protocol),
            }
        }
        Err(Error::Protocol)
    }

    pub async fn stats(&self) -> Result<Stats> {
        self.stats_after(0).await
    }

    /// 等待截至 queued_ns 的写入离开设备队列。离线时先交付失败通知。
    pub async fn stats_after(&self, queued_ns: u64) -> Result<Stats> {
        let op = if queued_ns == 0 { Op::Stats } else { Op::StatsAfter(queued_ns) };
        match Session::call(&self.session, op).await? {
            Reply::Stats(stats) => Ok(stats),
            _ => Err(Error::Protocol),
        }
    }

    pub async fn subscribe<T: Wire>(&self, name: &str) -> Result<Subscription<T>> {
        self.subscribe_with_depth(name, 1).await
    }

    pub async fn subscribe_with_depth<T: Wire>(&self, name: &str, depth: usize) -> Result<Subscription<T>> {
        let raw = self.raw_subscription(Direction::Tx, name, T::SIZE, depth).await?;
        Ok(Subscription { raw, ty: PhantomData })
    }

    /// 观察 daemon 已入队的 RX 指令。
    pub async fn observe<T: Wire>(&self, name: &str, depth: usize) -> Result<Subscription<T>> {
        let raw = self.raw_subscription(Direction::Rx, name, T::SIZE, depth).await?;
        Ok(Subscription { raw, ty: PhantomData })
    }

    pub async fn publisher<T: Wire>(&self, name: &str) -> Result<Publisher<T>> {
        let handle = Handle::bind(&self.session, Role::Writer, name, Mode::Queue, T::SIZE).await?;
        Ok(Publisher { handle, buf: vec![0; T::SIZE], ty: PhantomData })
    }

    pub async fn raw_subscription(
        &self, dir: Direction, name: &str, size: usize, depth: usize,
    ) -> Result<RawReceiver> {
        let handle = Handle::subscribe(&self.session, Role::reader(dir), name, size, depth).await?;
        Ok(RawReceiver { handle })
    }

    /// 按目录中的长度绑定。Tx 订阅板端数据，Rx 观察 daemon 已入队的写入。
    pub async fn raw_receiver(
        &self, dir: Direction, name: &str, size: usize, mode: Mode,
    ) -> Result<RawReceiver> {
        let handle = Handle::bind(&self.session, Role::reader(dir), name, mode, size).await?;
        Ok(RawReceiver { handle })
    }

    /// 按名称持续收取原始帧。长度跟随订阅确认，换代后调用方须重新核对目录和字段表。
    pub async fn follow(&self, dir: Direction, name: &str) -> Result<RawReceiver> {
        Ok(RawReceiver { handle: Handle::follow(&self.session, dir, name).await? })
    }

    pub async fn raw_publisher(&self, name: &str, size: usize) -> Result<RawPublisher> {
        let handle = Handle::bind(&self.session, Role::Writer, name, Mode::Queue, size).await?;
        Ok(RawPublisher { handle, size })
    }

    /// 单次写入。只在编码时的会话提交，等指令离开设备队列再释放写权限。
    pub async fn send_once(&self, name: &str, data: &[u8], generation: u32) -> Result<u32> {
        let writer = Handle::bind(&self.session, Role::Writer, name, Mode::Queue, data.len()).await?;
        self.write_once(writer, data, generation).await
    }

    async fn write_once(&self, mut writer: Handle, data: &[u8], generation: u32) -> Result<u32> {
        let request = writer.write(data, generation).await?;
        self.stats_after(u64::MAX).await?;
        if self.generation()? != generation {
            return Err(Error::Status(ipc::STALE));
        }
        writer.close().await?;
        Ok(request)
    }

    /// 先接好返回路径。收到订阅确认时，第一条回复可能已经在队列中。
    pub async fn listen(&self) -> Result<()> {
        if self.bytes.lock().unwrap().as_ref().is_some_and(|h| !h.is_invalidated()) {
            return Ok(());
        }
        let reader = Handle::bytes(&self.session, Role::Bytes).await?;
        let mut slot = self.bytes.lock().unwrap();
        if slot.as_ref().is_none_or(Handle::is_invalidated) {
            *slot = Some(reader);
        }
        Ok(())
    }

    /// 每次返回一条完整消息。同一 Board 由一个读者依次读取。
    pub async fn read(&self) -> Result<Arc<[u8]>> {
        self.listen().await?;
        let sample = poll_fn(|cx| self.bytes.lock().unwrap().as_mut().unwrap().poll_sample(cx)).await?;
        Ok(sample.ok_or(Error::Invalidated)?.data)
    }

    pub async fn write(&self, data: &[u8]) -> Result<u32> {
        let generation = self.generation()?;
        if data.is_empty() || data.len() > crate::device::USB_LIMIT {
            return Err(Error::Status(ipc::SIZE));
        }
        self.listen().await?;
        let writer = Handle::bytes(&self.session, Role::ByteWriter).await?;
        self.write_once(writer, data, generation).await
    }

    /// 独立录制 RX 入队样本。断线时保留未读样本，失败通知先于离线事件到达。
    pub async fn record_rx(&self, name: &str, size: usize) -> Result<RawReceiver> {
        let handle = Handle::bind(&self.session, Role::Recorder, name, Mode::Queue, size).await?;
        Ok(RawReceiver { handle })
    }

    /// 取出截至指定会话的全部录制失败通知。离线事件中的编号属于下一会话。
    pub fn take_rx_failures(&self, generation: u32) -> Vec<RxFailure> {
        self.session.lock().unwrap().take_rx_failures(generation)
    }
}

pub struct RawReceiver {
    handle: Handle,
}

pub type RawSample = Sample<Arc<[u8]>>;

impl RawReceiver {
    /// 注册到 Board::ready，返回当前读者的非零标识。
    pub fn watch(&mut self) -> usize {
        self.handle.watch()
    }

    /// 定长订阅长度改变或恢复被拒绝时，旧句柄永久失效。暂缺的通道继续等待。
    pub fn is_invalidated(&self) -> bool {
        self.handle.is_invalidated()
    }

    /// 换代前取完此会话已入队的录制样本，保留下一会话的数据。
    pub fn take_recorded(&mut self, generation: u32) -> Option<RawSample> {
        self.handle.take_recorded(generation)
    }

    pub async fn sample(&mut self) -> Result<Option<RawSample>> {
        poll_fn(|cx| self.poll_sample(cx)).await
    }

    pub fn poll_sample(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<RawSample>>> {
        self.handle.poll_sample(cx)
    }

    /// 本地累计丢弃或覆盖的样本数，含离线时清空的未读样本。
    pub fn skipped(&self) -> u64 {
        self.handle.skipped()
    }

    pub async fn close(self) -> Result<()> {
        self.handle.close().await
    }
}

pub struct RawPublisher {
    handle: Handle,
    size: usize,
}

impl RawPublisher {
    pub async fn publish(&mut self, data: &[u8], generation: u32) -> Result<u32> {
        if data.len() != self.size {
            return Err(Error::Size { expected: self.size, actual: data.len() });
        }
        self.handle.write(data, generation).await
    }

    pub async fn close(self) -> Result<()> {
        self.handle.close().await
    }
}

pub struct Subscription<T> {
    raw: RawReceiver,
    ty: PhantomData<T>,
}

impl<T: Wire> Subscription<T> {
    /// 与 Board::ready 配合使用。每次就绪后读取一帧。
    pub fn watch(&mut self) -> usize {
        self.raw.watch()
    }

    /// 原板或通道暂时离线时继续等。返回 None 表示通道已失效。
    pub async fn recv(&mut self) -> Result<Option<T>> {
        Ok(self.sample().await?.map(|s| s.data))
    }

    pub async fn sample(&mut self) -> Result<Option<Sample<T>>> {
        poll_fn(|cx| self.poll_sample(cx)).await
    }

    pub fn poll_sample(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Sample<T>>>> {
        self.raw.poll_sample(cx).map(|result| {
            let Some(sample) = result? else { return Ok(None) };
            Ok(Some(Sample {
                generation: sample.generation,
                host_mono_ns: sample.host_mono_ns,
                data: T::decode(&sample.data)?,
            }))
        })
    }

    /// 本地累计丢弃或覆盖的样本数，含离线时清空的未读样本，独立于 daemon 的统计。
    pub fn skipped(&self) -> u64 {
        self.raw.skipped()
    }

    pub async fn close(self) -> Result<()> {
        self.raw.close().await
    }
}

pub struct Publisher<T> {
    handle: Handle,
    buf: Vec<u8>,
    ty: PhantomData<T>,
}

impl<T: Wire> Publisher<T> {
    /// 成功时返回入队请求号，可与 WriteFailed 对照。
    pub async fn publish(&mut self, data: &T) -> Result<u32> {
        let generation = self.handle.generation()?;
        data.encode(&mut self.buf);
        self.handle.write(&self.buf, generation).await
    }

    pub async fn close(self) -> Result<()> {
        self.handle.close().await
    }
}
