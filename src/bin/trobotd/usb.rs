use super::linux::PollFd;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use trobot_protocol::device::usb::{Address, Port};

pub enum Event {
    Ready,
    Sent,
    Input(Vec<u8>),
}

type Out = Mutex<Option<Vec<u8>>>;

pub struct Worker {
    wake: UnixStream,
    events: mpsc::Receiver<io::Result<Event>>,
    out: Arc<Out>,
    busy: bool,
}

impl Worker {
    pub fn start(address: Address) -> io::Result<Self> {
        let (wake, mut notify) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        // 最多缓存 16 次 4 KiB IN 完成。先投递事件，再唤醒 poll。
        let (tx, events) = mpsc::sync_channel(16);
        let out = Arc::new(Mutex::new(None));
        let source = Arc::downgrade(&out);
        thread::Builder::new().name("usb".into()).spawn(move || {
            let mut post = |event| {
                tx.send(event).map_err(|_| io::ErrorKind::BrokenPipe)?;
                notify.write_all(&[1])
            };
            if let Err(e) = transfer(address, source, |event| post(Ok(event))) {
                let _ = post(Err(e));
            }
        })?;
        Ok(Self { wake, events, out, busy: false })
    }

    pub fn poll_fd(&self, writing: bool) -> PollFd {
        PollFd::new(&self.wake, writing && !self.busy)
    }

    pub fn submit(&mut self, bytes: &[u8]) {
        debug_assert!(!self.busy);
        *self.out.lock().unwrap() = Some(bytes.to_vec());
        self.busy = true;
    }

    // 工作线程已取走的帧必须等发送完成。
    pub fn cancel(&mut self) -> bool {
        if self.out.lock().unwrap().take().is_none() {
            return false;
        }
        self.busy = false;
        true
    }

    pub fn read(&mut self) -> io::Result<Event> {
        self.wake.read_exact(&mut [0])?;
        let event = self.events.try_recv().map_err(io::Error::other)??;
        if matches!(event, Event::Sent) {
            self.busy = false;
        }
        Ok(event)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // 工作线程可能已取得 slot 的强引用，离线时同步撤销尚未开始的 OUT。
        self.out.lock().unwrap().take();
    }
}

fn transfer(
    address: Address, out: Weak<Out>, mut post: impl FnMut(Event) -> io::Result<()>,
) -> io::Result<()> {
    let mut port = Port::open_at(address)?;
    post(Event::Ready)?;
    let mut buf = [0; 4096];
    loop {
        let Some(slot) = out.upgrade() else { return Ok(()) };
        let bytes = slot.lock().unwrap().take();
        drop(slot);
        if let Some(bytes) = bytes {
            port.send(&bytes)?;
            post(Event::Sent)?;
        }
        // 同步传输只在此线程内执行。空闲时每 2 ms 检查待发帧和会话退出。
        let n = port.receive(&mut buf, 2)?;
        if n != 0 {
            post(Event::Input(buf[..n].to_vec()))?;
        }
    }
}
