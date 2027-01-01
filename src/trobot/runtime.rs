use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Instant;

struct MainThread(Thread);

impl Wake for MainThread {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// 在当前线程等待一个 SDK 操作完成。socket 读写由 SDK 后台线程驱动。
pub fn block_on<T>(future: impl Future<Output = T>) -> T {
    drive(future, None).unwrap()
}

/// 超时后丢弃 Future。只用于允许取消的等待，例如 sample() 和 event()。
pub fn block_on_until<T>(future: impl Future<Output = T>, deadline: Instant) -> Option<T> {
    drive(future, Some(deadline))
}

fn drive<T>(future: impl Future<Output = T>, deadline: Option<Instant>) -> Option<T> {
    let waker = Waker::from(Arc::new(MainThread(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return Some(output);
        }
        if let Some(end) = deadline {
            thread::park_timeout(end.checked_duration_since(Instant::now())?);
        } else {
            thread::park();
        }
    }
}
