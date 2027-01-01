use super::{Result, STOP, display, listen_for_stop};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use trobot_protocol::device::direct::Port;
use trobot_protocol::device::discovery::{Board, Channel, Discovery, Progress, Stats};
use trobot_protocol::device::{Error, Message, SERIAL_LIMIT, USB_LIMIT};

const BENCH_ID: u16 = u16::MAX;
const BURST: u16 = 32;

fn is_stream(ch: &Channel) -> bool {
    ch.name == "stream" && matches!(usize::from(ch.size), SERIAL_LIMIT | USB_LIMIT)
}

struct Window {
    start: Option<Instant>,
    deadline: Instant,
    duration: Duration,
    frames: u64,
    sequenced: bool,
    next: u32,
    missing: u64,
    repeated: u64,
}

impl Window {
    fn new(duration: Duration, sequenced: bool) -> Self {
        // 设备可以在 INS 校准结束前接受订阅。
        Self {
            start: None, deadline: Instant::now() + Duration::from_secs(10), duration,
            frames: 0, sequenced, next: 0, missing: 0, repeated: 0,
        }
    }

    fn running(&self) -> bool {
        !STOP.load(Ordering::Relaxed) && Instant::now() < self.deadline
    }

    fn receive(&mut self, payload: &[u8]) -> bool {
        let now = Instant::now();
        if now >= self.deadline {
            return false;
        }
        // 首帧只建立计时和序号基线。
        if self.start.is_none() {
            self.start = Some(now);
            self.deadline = now + self.duration;
            if self.sequenced {
                self.next = u32::from_le_bytes(*payload.first_chunk().unwrap()).wrapping_add(1);
            }
            return false;
        }
        self.frames += 1;
        if self.sequenced {
            let sequence = u32::from_le_bytes(*payload.first_chunk().unwrap());
            let gap = sequence.wrapping_sub(self.next);
            if gap > i32::MAX as u32 {
                self.repeated += 1;
            } else {
                self.missing += u64::from(gap);
                self.next = sequence.wrapping_add(1);
            }
        }
        true
    }

    fn elapsed(&self) -> Result<Duration> {
        let start = self.start.ok_or("no samples received before stop or first-frame timeout")?;
        let elapsed = start.elapsed().min(self.duration);
        if elapsed.is_zero() {
            return Err("benchmark stopped before measurement".into());
        }
        Ok(elapsed)
    }

    fn report(&self, ch: &Channel, elapsed: Duration, before: &Stats, after: &Stats) -> Result<()> {
        if before.sessions != after.sessions {
            return Err("device session changed during benchmark".into());
        }
        throughput(ch, self.frames, elapsed);
        if self.sequenced {
            println!("sequence_missing={} duplicate_or_late={}", self.missing, self.repeated);
        }
        println!("device_tx_accepted={} device_tx_rejected={} device_tx_overwritten={}",
                 after.tx_accepted.wrapping_sub(before.tx_accepted),
                 after.tx_rejected.wrapping_sub(before.tx_rejected),
                 after.tx_overwritten.wrapping_sub(before.tx_overwritten));
        Ok(())
    }
}

fn throughput(ch: &Channel, frames: u64, elapsed: Duration) {
    let seconds = elapsed.as_secs_f64();
    let bytes = frames * u64::from(ch.size);
    let rate = bytes as f64 / seconds;
    println!("channel={} elapsed_s={seconds:.6} frames={frames} fps={:.1} payload_B={bytes} \
              payload_Bps={rate:.1} payload_Mbps={:.4}", ch.name, frames as f64 / seconds, rate * 8e-6);
}

fn bench_request(port: &mut Port, scan: &mut Discovery, count: u16) -> Result<()> {
    let mut request = scan.bench(count);
    let supported = port.query("bench", request.request(), 2, |msg| match request.receive(msg) {
        Ok(Progress::Ready(())) => Ok(Progress::Ready(true)),
        Ok(_) => Ok(Progress::Ignored),
        Err(Error::Status(7)) => Ok(Progress::Ready(false)),
        Err(e) => Err(e),
    })?;
    if supported != Some(true) {
        return Err("device lacks BENCH support, update Bridge or use benchmark firmware".into());
    }
    Ok(())
}

pub fn direct(port: &mut Port, scan: &mut Discovery, board: &Board, name: &str, duration: Duration) -> Result<()> {
    let ch = board.tx.iter().find(|ch| ch.name == name);
    if ch.is_none() && name != "stream" {
        return Err(format!("{} has no TX channel {name}", board.name).into());
    }
    receive(port, scan, board, ch, duration)
}

fn bench_channel(board: &Board, name: &str) -> Result<Channel> {
    if board.rx.len() == usize::from(BENCH_ID) || board.tx.len() == usize::from(BENCH_ID) {
        return Err("benchmark ID already in use".into());
    }
    Ok(Channel { id: BENCH_ID, name: name.into(), size: board.max_payload })
}

fn receive(
    port: &mut Port, scan: &mut Discovery, board: &Board, channel: Option<&Channel>, duration: Duration,
) -> Result<()> {
    listen_for_stop()?;
    let before = port.stats(scan)?;
    let stream;
    let ch = if let Some(ch) = channel {
        let mut sub = scan.subscription(ch, true);
        port.query("subscribe", sub.request(), 2, |msg| sub.receive(msg))?;
        ch
    } else {
        stream = bench_channel(board, "stream")?;
        bench_request(port, scan, BURST)?;
        &stream
    };
    let builtin = channel.is_none();
    let mut window = Window::new(duration, builtin || (board.name == "bench" && is_stream(ch)));
    let mut start_bytes = 0;
    let mut bytes = 0;
    let mut remaining = BURST;
    let result = (|| -> Result<Duration> {
        while window.running() {
            if builtin && remaining == 0 {
                bench_request(port, scan, BURST)?;
                remaining = BURST;
            }
            let warming_up = window.start.is_none();
            let sample = port.wait(|msg| {
                if msg.id != ch.id || msg.payload.len() != usize::from(ch.size) {
                    return Ok(Progress::Ignored);
                }
                Ok(Progress::Ready(window.receive(msg.payload)))
            })?;
            if builtin {
                remaining = if matches!(sample, Progress::Ignored) { 0 } else { remaining - 1 };
            }
            if warming_up {
                start_bytes = port.consumed_bytes();
            } else if matches!(sample, Progress::Ready(true)) {
                bytes = port.consumed_bytes() - start_bytes;
            }
        }
        window.elapsed()
    })();
    let ack = if builtin {
        bench_request(port, scan, 0)
    } else {
        let mut unsub = scan.subscription(ch, false);
        port.query("unsubscribe", unsub.request(), 2, |msg| unsub.receive(msg)).map(|_| ())
    };
    let elapsed = result?;
    ack?;
    let after = port.stats(scan)?;
    window.report(ch, elapsed, &before, &after)?;
    println!("path=direct uid={} stream_B={bytes} stream_Bps={:.1}",
             display::uid(&board.uid), bytes as f64 / elapsed.as_secs_f64());
    Ok(())
}

pub fn bandwidth(
    port: &mut Port, scan: &mut Discovery, board: &Board, duration: Duration, upload_only: bool,
) -> Result<()> {
    // 旧专用固件只按完整目录匹配，普通设备必须先确认临时测速 ID。
    let legacy = match (&board.tx[..], &board.rx[..]) {
        ([stream], [sink]) if board.name == "bench" && is_stream(stream)
            && sink.name == "sink" && sink.size == stream.size => Some((stream, sink)),
        _ => None,
    };
    if upload_only {
        listen_for_stop()?;
    } else {
        receive(port, scan, board, legacy.map(|(stream, _)| stream), duration)?;
        if STOP.load(Ordering::Relaxed) {
            return Ok(());
        }
    }
    if let Some((_, sink)) = legacy {
        return upload(port, scan, board, sink, duration);
    }
    let sink = bench_channel(board, "sink")?;
    bench_request(port, scan, u16::MAX)?;
    let result = upload(port, scan, board, &sink, duration);
    let stop = bench_request(port, scan, 0);
    result.and(stop)
}

fn upload(port: &mut Port, scan: &mut Discovery, board: &Board, sink: &Channel, duration: Duration) -> Result<()> {
    let mut payload = vec![0; usize::from(sink.size)];
    let mut last = port.stats(scan)?;
    let mut sent = 0u64;
    let mut accepted = 0u64;
    let mut invalid = 0u64;
    let start = Instant::now();
    loop {
        // 每批最多 16 帧，2 Mbaud 占线约 39 ms，115200 时可在统计查询重试期内排空。
        let batch_start = sent;
        for _ in 0..16 {
            if start.elapsed() >= duration || STOP.load(Ordering::Relaxed) {
                break;
            }
            payload[..4].copy_from_slice(&(sent as u32).to_le_bytes());
            port.send(Message { id: sink.id, payload: &payload })?;
            sent += 1;
        }
        if sent == batch_start {
            break;
        }
        let stats = port.stats(scan).map_err(|e| format!("upload unconfirmed after {sent} frames: {e}"))?;
        let count = stats.rx_accepted.wrapping_sub(last.rx_accepted);
        let bytes = stats.rx_bytes.wrapping_sub(last.rx_bytes);
        if stats.sessions != last.sessions || u64::from(count) > sent - batch_start
            || bytes != count * u32::from(sink.size)
        {
            return Err("device session or RX counters changed unexpectedly".into());
        }
        accepted += u64::from(count);
        invalid += u64::from(stats.rx_invalid.wrapping_sub(last.rx_invalid));
        last = stats;
    }
    let elapsed = start.elapsed();
    if sent == 0 {
        return Err("benchmark stopped before measurement".into());
    }
    throughput(sink, accepted, elapsed);
    println!("path=upload uid={} sent={sent} unaccepted={} device_rx_invalid={invalid}",
             display::uid(&board.uid), sent - accepted);
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn shared(board: trobot_protocol::trobot::Board, name: &str, duration: Duration) -> Result<()> {
    use trobot_protocol::trobot::{self, Direction, Mode, block_on, block_on_until};

    listen_for_stop()?;
    let state = board.state()?;
    let ch = block_on(board.channel(Direction::Tx, name))?;
    let sequenced = is_stream(&ch) && block_on(trobot::list())?.iter()
        .any(|dev| dev.uid == board.uid() && dev.name == "bench");
    let before = block_on(board.stats())?;
    let mut rx = block_on(board.raw_receiver(Direction::Tx, name, usize::from(ch.size), Mode::Queue))?;
    let mut window = Window::new(duration, sequenced);
    while window.running() {
        let deadline = window.deadline.min(Instant::now() + Duration::from_millis(200));
        if let Some(result) = block_on_until(rx.sample(), deadline) {
            let sample = result?.ok_or("channel invalidated during benchmark")?;
            if sample.generation != state.generation {
                return Err("device session changed during benchmark".into());
            }
            window.receive(&sample.data);
        } else if board.state()? != state {
            return Err(trobot::Error::Offline.into());
        }
    }
    let elapsed = window.elapsed()?;
    let skipped = rx.skipped();
    block_on(rx.close())?;
    let after = block_on(board.stats())?;
    if board.state()? != state {
        return Err(trobot::Error::Offline.into());
    }
    window.report(&ch, elapsed, &before.device, &after.device)?;
    println!("path=daemon uid={} queue_drop={} sdk_skipped={skipped}",
             display::uid(&board.uid()), after.queue_drop - before.queue_drop);
    Ok(())
}

#[test]
fn warmup_wrap_gaps_and_late_frames() {
    let mut window = Window::new(Duration::from_secs(5), true);
    assert!(!window.receive(&u32::MAX.to_le_bytes()));
    for sequence in [0u32, 3, 3, 2, 4] {
        assert!(window.receive(&sequence.to_le_bytes()));
    }
    window.deadline = Instant::now();
    assert!(!window.receive(&10u32.to_le_bytes()));
    assert_eq!((window.frames, window.missing, window.repeated), (5, 2, 2));
}
