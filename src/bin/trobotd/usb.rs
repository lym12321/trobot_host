use super::linux::PollFd;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use trobot_protocol::device::usb::{Address, FRAME, Port};

pub enum Event {
    Ready,
    Sent,
    Input(Vec<u8>),
}

type Out = Mutex<Option<Vec<u8>>>;

struct Events {
    tx: mpsc::SyncSender<io::Result<Event>>,
    notify: UnixStream,
    closed: bool,
}

impl Events {
    fn post(&mut self, event: io::Result<Event>) -> bool {
        if self.closed {
            return false;
        }
        let failed = event.is_err();
        let delivered = self.tx.send(event).is_ok() && self.notify.write_all(&[1]).is_ok();
        self.closed = failed || !delivered;
        !self.closed
    }
}

pub struct Worker {
    wake: UnixStream,
    events: mpsc::Receiver<io::Result<Event>>,
    out: Arc<Out>,
    kick: mpsc::SyncSender<()>,
    busy: bool,
}

impl Worker {
    pub fn start(address: Address) -> io::Result<Self> {
        let (wake, notify) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        // 先投递事件，再唤醒 poll。
        let (tx, events) = mpsc::sync_channel(16);
        let (kick, requests) = mpsc::sync_channel(1);
        let out = Arc::new(Mutex::new(None));
        let source = Arc::downgrade(&out);
        thread::Builder::new().name("usb".into()).spawn(move || {
            let events = Mutex::new(Events { tx, notify, closed: false });
            if let Err(e) = transfer(address, source, requests, &events) {
                events.lock().unwrap().post(Err(e));
            }
        })?;
        Ok(Self { wake, events, out, kick, busy: false })
    }

    pub fn poll_fd(&self, writing: bool) -> PollFd {
        PollFd::new(&self.wake, writing && !self.busy)
    }

    pub fn submit(&mut self, bytes: &[u8]) {
        debug_assert!(!self.busy);
        *self.out.lock().unwrap() = Some(bytes.to_vec());
        self.busy = true;
        // 撤销后留下的唤醒也能取走下一帧。线程退出由 wake 的错误或挂断报告。
        let _ = self.kick.try_send(());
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
    address: Address, out: Weak<Out>, requests: mpsc::Receiver<()>,
    events: &Mutex<Events>,
) -> io::Result<()> {
    let port = Port::open_at(address)?;
    if !events.lock().unwrap().post(Ok(Event::Ready)) {
        return Ok(());
    }
    thread::scope(|scope| {
        let send = || {
            for () in requests {
                // 串行投递完成事件，确保快速返回的 ACK 排在 Sent 之后。
                let mut events = events.lock().unwrap();
                if events.closed {
                    break;
                }
                let Some(slot) = out.upgrade() else { break };
                let bytes = slot.lock().unwrap().take();
                drop(slot);
                let Some(bytes) = bytes else { continue };
                if !events.post(port.send(&bytes).map(|_| Event::Sent)) {
                    break;
                }
            }
        };
        thread::Builder::new().name("usb-out".into()).spawn_scoped(scope, send)?;
        let mut buf = [0; FRAME];
        while out.strong_count() != 0 {
            // IN 完成即返回，空闲超时只用于检查 Worker 是否已退出。
            let input = match port.receive(&mut buf, 50) {
                Ok(0) => continue,
                Ok(n) => Ok(Event::Input(buf[..n].to_vec())),
                Err(e) => Err(e),
            };
            if !events.lock().unwrap().post(input) {
                break;
            }
        }
        Ok(())
    })
}
