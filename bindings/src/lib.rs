//! Linux C ABI. 句柄由此库创建和释放，数据缓冲区始终归调用者。
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use trobot_protocol::device::USB_LIMIT;
use trobot_protocol::device::discovery::{format_uid, parse_uid};
use trobot_protocol::trobot::{
    self, Board, Direction, Error, Event, RawReceiver, RawPublisher, block_on, block_on_until,
};

const INVALID: c_int = 1;
const SIZE: c_int = 6;
const IO: c_int = 10;
const AGAIN: c_int = -1;
const INVALIDATED: c_int = -2;
const DISCONNECTED: c_int = -3;
const PROTOCOL: c_int = -4;
const INTERNAL: c_int = -5;
const RAW_UNSUPPORTED: c_int = -6;
const NO_RECEIVER: c_int = -7;

type Result<T> = std::result::Result<T, c_int>;

fn status(error: Error) -> c_int {
    match error {
        Error::Status(code) => code.into(),
        Error::Offline => 5,
        Error::Size { .. } => SIZE,
        Error::Limit => 9,
        Error::Io(std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => DISCONNECTED,
        Error::Io(_) => IO,
        Error::Invalidated => INVALIDATED,
        Error::Disconnected => DISCONNECTED,
        Error::Protocol => PROTOCOL,
        Error::RawUnsupported => RAW_UNSUPPORTED,
        Error::NoReceiver => NO_RECEIVER,
    }
}

#[unsafe(no_mangle)]
extern "C" fn trobot_error_string(code: c_int) -> *const c_char {
    match code {
        0 => c"success",
        INVALID => c"invalid argument or closed handle",
        2 => c"board or channel not found",
        3 => c"multiple matching boards, specify a unique name or UID",
        4 => c"channel busy",
        5 => c"device offline",
        SIZE => c"payload size mismatch",
        7 => c"stale generation",
        8 => c"schema unavailable",
        9 => c"resource limit exceeded",
        IO => c"I/O error connecting to trobotd or transferring data",
        AGAIN => c"no data available",
        INVALIDATED => c"channel invalidated",
        DISCONNECTED => c"cannot reach trobotd",
        PROTOCOL => c"invalid name or protocol error",
        INTERNAL => c"internal SDK error",
        RAW_UNSUPPORTED => c"raw messages require an updated trobotd and Bridge firmware",
        NO_RECEIVER => c"board has no bridge::on_receive callback",
        _ => c"unknown trobotd status",
    }.as_ptr()
}

fn call(action: impl FnOnce() -> Result<()>) -> c_int {
    match catch_unwind(AssertUnwindSafe(action)) {
        Ok(Ok(())) => 0,
        Ok(Err(code)) => code,
        Err(_) => INTERNAL,
    }
}

// C 字符串在同步调用返回前有效。输出指针可指向未初始化的存储。
unsafe fn text<'a>(ptr: *const c_char) -> Result<&'a str> {
    if ptr.is_null() {
        return Err(INVALID);
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().map_err(|_| INVALID)
}

unsafe fn create<T>(out: *mut *mut T, open: impl FnOnce() -> Result<T>) -> c_int {
    call(|| {
        if out.is_null() {
            return Err(INVALID);
        }
        unsafe { out.write(std::ptr::null_mut()) };
        let handle = Box::new(open()?);
        unsafe { out.write(Box::into_raw(handle)) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_devices(
    visit: Option<extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int, *const c_char)>,
    ctx: *mut c_void,
) -> c_int {
    call(|| {
        let visit = visit.ok_or(INVALID)?;
        for dev in block_on(trobot::list()).map_err(status)? {
            let name = CString::new(dev.name).map_err(|_| PROTOCOL)?;
            let uid = CString::new(format_uid(&dev.uid)).unwrap();
            let transport = CString::new(dev.transport.unwrap_or("")).unwrap();
            visit(ctx, name.as_ptr(), uid.as_ptr(), dev.online.into(), transport.as_ptr());
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_open_single(out: *mut *mut Board) -> c_int {
    unsafe { create(out, || block_on(trobot::open_single()).map_err(status)) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_open(name: *const c_char, out: *mut *mut Board) -> c_int {
    unsafe { create(out, || block_on(trobot::open(text(name)?)).map_err(status)) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_open_uid(hex24: *const c_char, out: *mut *mut Board) -> c_int {
    let open = || {
        let hex = unsafe { text(hex24)? };
        let uid = parse_uid(hex).ok_or(INVALID)?;
        block_on(trobot::open_uid(&uid)).map_err(status)
    };
    unsafe { create(out, open) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_open_for(
    name: *const c_char, hex24: *const c_char, timeout_ms: u32, out: *mut *mut Board,
) -> c_int {
    let open = || {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        let attempt = async {
            let board = match (name.is_null(), hex24.is_null()) {
                (true, true) => trobot::open_single().await,
                (false, true) => trobot::open(unsafe { text(name)? }).await,
                (true, false) => {
                    let uid = parse_uid(unsafe { text(hex24)? }).ok_or(INVALID)?;
                    trobot::open_uid(&uid).await
                }
                (false, false) => return Err(INVALID),
            };
            board.map_err(status)
        };
        block_on_until(attempt, deadline).unwrap_or(Err(AGAIN))
    };
    unsafe { create(out, open) }
}

fn direction(dir: c_int) -> Result<Direction> {
    match dir {
        0 => Ok(Direction::Tx),
        1 => Ok(Direction::Rx),
        _ => Err(INVALID),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_generation(board: Option<&Board>, out: *mut u32) -> c_int {
    call(|| {
        if out.is_null() {
            return Err(INVALID);
        }
        let generation = board.ok_or(INVALID)?.generation().map_err(status)?;
        unsafe { out.write(generation) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_wait_channel(
    board: Option<&Board>, dir: c_int, name: *const c_char, timeout_ms: u32,
) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        let dir = direction(dir)?;
        let name = unsafe { text(name)? };
        if timeout_ms == 0 {
            return match block_on(board.channel(dir, name)) {
                Ok(_) => Ok(()),
                Err(Error::Offline | Error::Disconnected | Error::Status(trobot_protocol::ipc::NOT_FOUND)) => Err(AGAIN),
                Err(e) => Err(status(e)),
            };
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        block_on_until(board.wait_channel(dir, name), deadline).ok_or(AGAIN)?.map_err(status)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_channels(
    board: Option<&Board>, visit: Option<extern "C" fn(*mut c_void, c_int, *const c_char, u16)>,
    ctx: *mut c_void,
) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        let visit = visit.ok_or(INVALID)?;
        let generation = board.generation().map_err(status)?;
        let tx = block_on(board.channels(Direction::Tx)).map_err(status)?;
        let rx = block_on(board.channels(Direction::Rx)).map_err(status)?;
        if board.generation().map_err(status)? != generation {
            return Err(5);
        }
        for (dir, channels) in [(Direction::Tx, tx), (Direction::Rx, rx)] {
            for ch in channels {
                let name = CString::new(ch.name).map_err(|_| PROTOCOL)?;
                visit(ctx, dir as c_int, name.as_ptr(), ch.size);
            }
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_schema(
    board: Option<&Board>, dir: c_int, name: *const c_char,
    visit: Option<extern "C" fn(*mut c_void, *const c_char, c_int, u16, u16)>, ctx: *mut c_void,
    size: *mut u16, generation: *mut u32,
) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        let visit = visit.ok_or(INVALID)?;
        if size.is_null() || generation.is_null() {
            return Err(INVALID);
        }
        let dir = direction(dir)?;
        let name = unsafe { text(name)? };
        let session = board.generation().map_err(status)?;
        let ch = block_on(board.channel(dir, name)).map_err(status)?;
        let fields = block_on(board.schema(dir, &ch)).map_err(status)?;
        if board.generation().map_err(status)? != session {
            return Err(5);
        }
        for field in fields {
            let name = CString::new(field.name).map_err(|_| PROTOCOL)?;
            visit(ctx, name.as_ptr(), field.kind as c_int, field.offset, field.count);
        }
        unsafe {
            size.write(ch.size);
            generation.write(session);
        }
        Ok(())
    })
}

#[repr(C)]
struct Stats {
    tx_accepted: u32, tx_bytes: u32, tx_rejected: u32, tx_overwritten: u32,
    rx_accepted: u32, rx_bytes: u32, rx_invalid: u32, sessions: u32,
    queue_drop: u64, latest_overwrite: u64, write_failed: u64,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_get_stats(board: Option<&Board>, out: *mut Stats) -> c_int {
    call(|| {
        if out.is_null() {
            return Err(INVALID);
        }
        let stats = block_on(board.ok_or(INVALID)?.stats()).map_err(status)?;
        let d = stats.device;
        let result = Stats {
            tx_accepted: d.tx_accepted, tx_bytes: d.tx_bytes, tx_rejected: d.tx_rejected,
            tx_overwritten: d.tx_overwritten, rx_accepted: d.rx_accepted, rx_bytes: d.rx_bytes,
            rx_invalid: d.rx_invalid, sessions: d.sessions, queue_drop: stats.queue_drop,
            latest_overwrite: stats.latest_overwrite, write_failed: stats.write_failed,
        };
        unsafe { out.write(result) };
        Ok(())
    })
}

#[repr(C)]
struct BoardEvent {
    kind: u32,
    generation: u32,
    request: u32,
    handle: u32,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_poll_event(board: Option<&Board>, out: *mut BoardEvent) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        if out.is_null() {
            return Err(INVALID);
        }
        let Poll::Ready(event) = board.poll_event(&mut Context::from_waker(Waker::noop())) else {
            return Err(AGAIN);
        };
        let event = match event.map_err(status)? {
            Event::State(state) => BoardEvent {
                kind: state.online.into(), generation: state.generation, request: 0, handle: 0,
            },
            Event::WriteFailed { generation, request, handle } => BoardEvent {
                kind: 2, generation, request, handle,
            },
        };
        unsafe { out.write(event) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_wait_ready(board: Option<&Board>, timeout_ms: u32, out: *mut usize) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        if out.is_null() {
            return Err(INVALID);
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        let id = block_on_until(board.ready(), deadline).ok_or(AGAIN)?.map_err(status)?;
        unsafe { out.write(id) };
        Ok(())
    })
}

struct Channel<T> {
    raw: T,
    size: usize,
}

#[repr(C)]
struct SampleInfo {
    generation: u32,
    host_mono_ns: u64,
    skipped: u64,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_subscription_open(
    board: Option<&Board>, dir: c_int, name: *const c_char, size: usize, depth: usize,
    watch: *mut usize, out: *mut *mut Channel<RawReceiver>,
) -> c_int {
    let open = || {
        let board = board.ok_or(INVALID)?;
        let name = unsafe { text(name)? };
        let dir = direction(dir)?;
        let mut raw = block_on(board.raw_subscription(dir, name, size, depth)).map_err(status)?;
        if !watch.is_null() {
            unsafe { watch.write(raw.watch()) };
        }
        Ok(Channel { raw, size })
    };
    unsafe { create(out, open) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_sample(
    receiver: Option<&mut Channel<RawReceiver>>, data: *mut u8, size: usize, info: *mut SampleInfo,
    wait: c_int,
) -> c_int {
    let timeout = match wait {
        0 => Some(0),
        1 => None,
        _ => return INVALID,
    };
    unsafe { sample(receiver, data, size, info, timeout) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_sample_for(
    receiver: Option<&mut Channel<RawReceiver>>, data: *mut u8, size: usize, info: *mut SampleInfo,
    timeout_ms: u32,
) -> c_int {
    unsafe { sample(receiver, data, size, info, Some(timeout_ms)) }
}

unsafe fn sample(
    receiver: Option<&mut Channel<RawReceiver>>, data: *mut u8, size: usize, info: *mut SampleInfo,
    timeout_ms: Option<u32>,
) -> c_int {
    call(|| {
        let receiver = receiver.ok_or(INVALID)?;
        if size != receiver.size {
            return Err(SIZE);
        }
        if data.is_null() || info.is_null() {
            return Err(INVALID);
        }
        let raw = &mut receiver.raw;
        let result = match timeout_ms {
            None => block_on(raw.sample()),
            Some(0) => match raw.poll_sample(&mut Context::from_waker(Waker::noop())) {
                Poll::Pending => return Err(AGAIN),
                Poll::Ready(result) => result,
            },
            Some(ms) => {
                let deadline = Instant::now() + Duration::from_millis(ms.into());
                block_on_until(raw.sample(), deadline).ok_or(AGAIN)?
            }
        };
        let sample = result.map_err(status)?.ok_or(INVALIDATED)?;
        if sample.data.len() != size {
            return Err(SIZE);
        }
        let meta = SampleInfo {
            generation: sample.generation, host_mono_ns: sample.host_mono_ns, skipped: raw.skipped(),
        };
        unsafe {
            data.copy_from_nonoverlapping(sample.data.as_ptr(), size);
            info.write(meta);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_publisher_open(
    board: Option<&Board>, name: *const c_char, size: usize, out: *mut *mut Channel<RawPublisher>,
) -> c_int {
    let open = || {
        let board = board.ok_or(INVALID)?;
        let name = unsafe { text(name)? };
        let raw = block_on(board.raw_publisher(name, size)).map_err(status)?;
        Ok(Channel { raw, size })
    };
    unsafe { create(out, open) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_publish(
    sender: Option<&mut Channel<RawPublisher>>, generation: u32, data: *const u8, size: usize, request: *mut u32,
) -> c_int {
    call(|| {
        let sender = sender.ok_or(INVALID)?;
        if size != sender.size {
            return Err(SIZE);
        }
        if data.is_null() || request.is_null() {
            return Err(INVALID);
        }
        let data = unsafe { std::slice::from_raw_parts(data, size) };
        let id = block_on(sender.raw.publish(data, generation)).map_err(status)?;
        unsafe { request.write(id) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_read(
    board: Option<&Board>, data: *mut u8, capacity: usize, size: *mut usize, timeout_ms: u32,
) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        if data.is_null() || size.is_null() {
            return Err(INVALID);
        }
        if capacity < USB_LIMIT {
            return Err(SIZE);
        }
        block_on(board.listen()).map_err(status)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        let bytes = block_on_until(board.read(), deadline).ok_or(AGAIN)?.map_err(status)?;
        if bytes.len() > capacity {
            return Err(SIZE);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            size.write(bytes.len());
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_write(
    board: Option<&Board>, data: *const u8, size: usize, request: *mut u32,
) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        if request.is_null() || data.is_null() {
            return Err(INVALID);
        }
        if !(1..=USB_LIMIT).contains(&size) {
            return Err(SIZE);
        }
        let data = unsafe { std::slice::from_raw_parts(data, size) };
        let id = block_on(board.write(data)).map_err(status)?;
        unsafe { request.write(id) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn trobot_send_once(
    board: Option<&Board>, name: *const c_char, generation: u32, data: *const u8, size: usize,
    request: *mut u32,
) -> c_int {
    call(|| {
        let board = board.ok_or(INVALID)?;
        let name = unsafe { text(name)? };
        if request.is_null() || data.is_null() || !(1..=65535).contains(&size) {
            return Err(INVALID);
        }
        let data = unsafe { std::slice::from_raw_parts(data, size) };
        let id = block_on(board.send_once(name, data, generation)).map_err(status)?;
        unsafe { request.write(id) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
extern "C" fn trobot_subscription_close(receiver: Option<Box<Channel<RawReceiver>>>) -> c_int {
    call(|| match receiver {
        Some(receiver) => block_on(receiver.raw.close()).map_err(status),
        None => Ok(()),
    })
}

#[unsafe(no_mangle)]
extern "C" fn trobot_publisher_close(sender: Option<Box<Channel<RawPublisher>>>) -> c_int {
    call(|| match sender {
        Some(sender) => block_on(sender.raw.close()).map_err(status),
        None => Ok(()),
    })
}

#[unsafe(no_mangle)]
extern "C" fn trobot_board_close(board: Option<Box<Board>>) -> c_int {
    call(|| {
        drop(board);
        Ok(())
    })
}
