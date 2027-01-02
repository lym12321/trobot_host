use super::{Command, Result, display, listen_for_stop, log::Log, parse_count, running, send, write_sample};
use std::future::poll_fn;
use std::io::{self, IsTerminal};
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use trobot_protocol::device::discovery::parse_uid;
use trobot_protocol::ipc;
use trobot_protocol::trobot::{self, Board, Channel, Direction, Event, Field, RawReceiver, RawSample,
                              block_on, block_on_until, now_ns};

fn connection_error(error: trobot::Error) -> Box<dyn std::error::Error> {
    let trobot::Error::Io(kind) = error else { return error.into() };
    match ipc::socket_path() {
        Err(e) => e.into(),
        Ok(_) if matches!(kind, io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            "cannot reach trobotd. Start 'trobotd' or run 'systemctl --user start trobotd'".into()
        }
        Ok(path) => format!("cannot reach trobotd at {} ({kind})", path.display()).into(),
    }
}

fn devices() -> Result<Vec<trobot::Device>> {
    block_on(trobot::list()).map_err(connection_error)
}

fn open(target: Option<&str>) -> Result<Board> {
    let Some(target) = target else {
        return match block_on(trobot::open_single()) {
            Err(trobot::Error::Offline) => Err("no boards online, check 'trobot list' and the trobotd log".into()),
            Err(trobot::Error::Status(ipc::AMBIGUOUS)) => {
                Err("multiple boards online, specify BOARD or BOARD/CHANNEL using 'trobot list'".into())
            }
            result => result.map_err(connection_error),
        };
    };
    let result = if let Some(uid) = parse_uid(target) {
        block_on(trobot::open_uid(&uid))
    } else {
        block_on(trobot::open(target))
    };
    match result {
        Err(trobot::Error::Status(ipc::NOT_FOUND)) => {
            Err(format!("board '{target}' not found, see 'trobot list'").into())
        }
        Err(trobot::Error::Offline) => {
            Err(format!("board '{target}' offline, see 'trobot list'").into())
        }
        result => result.map_err(connection_error),
    }
}

pub fn channel(board: &Board, dir: Direction, name: &str) -> Result<Channel> {
    match block_on(board.channel(dir, name)) {
        Err(trobot::Error::Status(ipc::NOT_FOUND)) => {
            let other = block_on(board.channel(super::opposite(dir), name)).is_ok();
            let message = display::missing_channel(dir, name, other);
            Err(format!("{message}, see 'trobot channels {}'", display::uid(&board.uid())).into())
        }
        result => Ok(result?),
    }
}

pub fn run(command: Command<'_>) -> Result<()> {
    match command {
        Command::List => {
            let devices = devices()?;
            if devices.is_empty() {
                eprintln!("trobotd is running, waiting for a board. Check 'journalctl --user -u trobotd' if connected.");
            }
            for dev in devices {
                let status = if dev.online { "online" } else { "offline" };
                let link = dev.transport.map_or(String::new(), |s| format!("  {s}"));
                println!("{}  {}  {status}{link}", dev.name, display::uid(&dev.uid));
            }
        }
        Command::Channels { board, schema } => {
            let board = open(board)?;
            let mut empty = true;
            for dir in [Direction::Tx, Direction::Rx] {
                for ch in block_on(board.channels(dir))? {
                    empty = false;
                    display::channel(dir, &ch);
                    if schema {
                        display::schema(&block_on(board.schema(dir, &ch))?);
                    }
                }
            }
            if empty {
                display::empty_channels();
            }
        }
        Command::Stats(target) => {
            let board = open(target)?;
            let stats = block_on(board.stats())?;
            if io::stdout().is_terminal() {
                display::stats(&board.uid(), &stats.device);
                println!("client  queue_drop={}  latest_overwrite={}  write_failed={}",
                         stats.queue_drop, stats.latest_overwrite, stats.write_failed);
            } else {
                println!("{stats:?}");
            }
        }
        Command::Bench { board, name, duration } => super::bench::shared(open(board)?, name, duration)?,
        Command::Bandwidth { .. } => {
            return Err("use 'trobot --usb bench' for a direct link test or 'trobot bench [BOARD/]CHANNEL' with trobotd".into());
        }
        Command::Read { board, count } => {
            let board = open(board)?;
            block_on(board.listen())?;
            super::read_bytes(count, |line| {
                let Some(data) = block_on_until(board.read(), Instant::now() + Duration::from_millis(200)) else {
                    return Ok(false);
                };
                display::payload(line, &[], &data?);
                Ok(true)
            })?;
        }
        Command::Write { board, data } => {
            let board = open(board)?;
            let request = block_on(board.write(&data))?;
            println!("raw  {} B  submitted request={request}", data.len());
        }
        Command::Send { board, name, args } => {
            let board = open(board)?;
            let generation = board.generation()?;
            let ch = channel(&board, Direction::Rx, name)?;
            let payload = send::encode(&ch, args, || Ok(block_on(board.schema(Direction::Rx, &ch))?))?;
            let mut writer = match block_on(board.raw_publisher(name, payload.len())) {
                Err(trobot::Error::Status(ipc::BUSY)) => return Err(format!("{name}: writer busy").into()),
                result => result?,
            };
            let request = block_on(writer.publish(&payload, generation))?;
            // 关闭 Writer 会撤销排队指令。等到 daemon 收到统计请求时已入队的指令全部离队。
            let stats = block_on(board.stats_after(u64::MAX))
                .map_err(|e| format!("write {request} unconfirmed: {e}"))?;
            block_on(writer.close())?;
            if stats.write_failed != 0 || board.generation()? != generation {
                return Err(format!("write {request} failed or session changed").into());
            }
            println!("{name}  {} B  submitted request={request}", payload.len());
        }
        Command::Watch { board, name, dir, raw, count } => {
            stream(open(board)?, &[(dir, name)], raw, count, None)?;
        }
    }
    Ok(())
}

pub fn record(args: &[&str]) -> Result<()> {
    let (target, args) = match args {
        ["--all" | "--output" | "--count", ..] => (None, args),
        [board, rest @ ..] if !board.contains(':') => (Some(*board), rest),
        _ => (None, args),
    };
    let mut names = Vec::new();
    let mut all = false;
    let mut count = None;
    let mut path = None;
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        match arg {
            "--all" if !all => all = true,
            "--count" if count.is_none() => count = Some(parse_count(args.next())?),
            "--output" if path.is_none() => path = Some(args.next().ok_or("expected output path")?),
            _ => {
                let channel = match arg.split_once(':') {
                    Some(("tx", name)) => (Direction::Tx, name),
                    Some(("rx", name)) => (Direction::Rx, name),
                    _ => return Err(format!("expected tx:NAME or rx:NAME, got {arg}").into()),
                };
                if names.contains(&channel) {
                    return Err(format!("duplicate channel {arg}").into());
                }
                names.push(channel);
            }
        }
    }
    if all != names.is_empty() {
        return Err("select --all or one or more tx:NAME / rx:NAME".into());
    }
    let board = open(target)?;
    for &(dir, name) in &names {
        channel(&board, dir, name)?;
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let uid = display::uid(&board.uid());
    let target = target.unwrap_or(&uid);
    let default = format!("{target}-{stamp}.trlog");
    let path = path.unwrap_or(&default);
    let log = Log::create(path)?;
    eprintln!("recording {uid} to {path}");
    stream(board, &names, false, count, Some(log))
}

struct Track {
    dir: Direction,
    ch: Channel,
    fields: Vec<Field>,
    rx: RawReceiver,
    waiting: bool,
    last_rx: u64,
}

fn bind(board: &Board, dir: Direction, ch: &Channel, log: &mut Option<Log>) -> Result<RawReceiver> {
    let size = usize::from(ch.size);
    if dir == Direction::Rx && let Some(log) = log && log.rx_failures {
        match block_on(board.record_rx(&ch.name, size)) {
            Ok(rx) => return Ok(rx),
            Err(trobot::Error::Status(ipc::INVALID)) => {
                eprintln!("trobotd lacks RX failure reporting, recording queued writes only");
                log.entry(format_args!("event {} rx_failures_unavailable", now_ns()), &[])?;
                log.rx_failures = false;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(block_on(board.follow(dir, &ch.name))?)
}

fn fields(
    board: &Board, dir: Direction, ch: &Channel, selected: bool, raw: bool, log: &mut Option<Log>,
) -> Result<Vec<Field>> {
    if let Some(log) = log {
        log.entry(format_args!("channel {dir:?} {} {} {} {selected}", ch.id, ch.name, ch.size), &[])?;
        let mut bodies = Vec::new();
        match block_on(board.read_schema(dir, ch, |body| bodies.push(body))) {
            Ok(_) => {
                for body in bodies {
                    log.entry(format_args!("schema"), &body)?;
                }
            }
            Err(trobot::Error::Protocol | trobot::Error::Status(ipc::IO)) => {
                log.entry(format_args!("schema_error {dir:?} {}", ch.name), &[])?;
            }
            Err(error) => return Err(error.into()),
        }
    } else if !raw {
        return Ok(block_on(board.schema(dir, ch))?);
    }
    Ok(Vec::new())
}

fn catalog(
    board: &Board, names: &[(Direction, &str)], raw: bool, log: &mut Option<Log>, tracks: &mut Vec<Track>,
) -> Result<u32> {
    let generation = board.generation()?;
    let mut current = 0;
    if let Some(log) = log {
        let dev = block_on(board.device())?;
        let wall = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let uid = display::uid(&board.uid());
        log.entry(format_args!("session {generation} {uid} {} {} {wall}", dev.name, now_ns()), &[])?;
    }
    for dir in [Direction::Tx, Direction::Rx] {
        let entries = if log.is_some() {
            block_on(board.channels(dir))?
        } else if dir == names[0].0 {
            let name = names[0].1;
            if tracks.is_empty() {
                vec![channel(board, dir, name)?]
            } else {
                match block_on(board.channel(dir, name)) {
                    Err(trobot::Error::Status(ipc::NOT_FOUND)) => continue,
                    result => vec![result?],
                }
            }
        } else {
            continue;
        };
        for ch in entries {
            let selected = names.is_empty() || names.contains(&(dir, &ch.name));
            let fields = fields(board, dir, &ch, selected, raw, log)?;
            if !selected {
                continue;
            }
            // 原地更新目录，后续查询掉线时仍能取完已绑定通道的录制样本。
            let old = tracks.iter().position(|t| t.dir == dir && t.ch.name == ch.name);
            let index = if let Some(i) = old {
                tracks[i].ch = ch;
                tracks[i].fields = fields;
                tracks[i].waiting = false;
                tracks[i].last_rx = 0;
                i
            } else {
                let rx = bind(board, dir, &ch, log)?;
                tracks.push(Track { dir, ch, fields, rx, waiting: false, last_rx: 0 });
                tracks.len() - 1
            };
            tracks.swap(current, index);
            current += 1;
        }
    }
    if board.generation()? != generation {
        return Err(trobot::Error::Offline.into());
    }
    if !names.is_empty() && tracks.len() != names.len() {
        return Err("selected channel disappeared".into());
    }
    if tracks.is_empty() {
        return Err("board has no channels".into());
    }
    // 由 SDK 恢复迟到的订阅。其余通道可以立即收帧。
    for track in &mut tracks[current..] {
        track.waiting = true;
        track.last_rx = 0;
        let dir = if track.dir == Direction::Tx { "TX" } else { "RX" };
        eprintln!("waiting for {dir} channel '{}'", track.ch.name);
    }
    Ok(generation)
}

fn refresh(board: &Board, track: &mut Track, raw: bool, log: &mut Option<Log>, generation: u32) -> Result<()> {
    if board.generation()? != generation {
        return Err(trobot::Error::Offline.into());
    }
    if track.waiting {
        let ch = block_on(board.channel(track.dir, &track.ch.name))?;
        track.fields = fields(board, track.dir, &ch, true, raw, log)?;
        track.ch = ch;
        track.waiting = false;
    }
    if track.rx.is_invalidated() {
        track.rx = bind(board, track.dir, &track.ch, log)?;
    }
    if board.generation()? != generation {
        return Err(trobot::Error::Offline.into());
    }
    Ok(())
}

enum Update {
    Event(Event),
    Sample(usize, Option<RawSample>),
}

fn next(board: &mut Board, tracks: &mut [Track], start: usize, deadline: Instant) -> Result<Option<Update>> {
    let wait = poll_fn(|cx| {
        if let Poll::Ready(event) = board.poll_event(cx) {
            return Poll::Ready(event.map(Update::Event));
        }
        for offset in 0..tracks.len() {
            let i = (start + offset) % tracks.len();
            if let Poll::Ready(sample) = tracks[i].rx.poll_sample(cx) {
                return Poll::Ready(sample.map(|sample| Update::Sample(i, sample)));
            }
        }
        Poll::Pending
    });
    Ok(block_on_until(wait, deadline).transpose()?)
}

fn counters(board: &Board, log: &mut Log, tracks: &[Track], through: u64) -> Result<bool> {
    let skipped: u64 = tracks.iter().map(|track| track.rx.skipped()).sum();
    match block_on(board.stats_after(through)) {
        Ok(stats) => {
            let d = stats.device;
            log.entry(format_args!(
                "stats {} skipped={skipped} tx_accepted={} tx_bytes={} tx_rejected={} tx_overwritten={} \
                 rx_accepted={} rx_bytes={} rx_invalid={} sessions={} queue_drop={} latest_overwrite={} write_failed={}",
                now_ns(), d.tx_accepted, d.tx_bytes, d.tx_rejected, d.tx_overwritten,
                d.rx_accepted, d.rx_bytes, d.rx_invalid, d.sessions, stats.queue_drop,
                stats.latest_overwrite, stats.write_failed,
            ), &[])?;
        }
        Err(trobot::Error::Offline | trobot::Error::Disconnected) => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    Ok(true)
}

fn record_sample(log: &mut Log, track: &mut Track, sample: RawSample) -> Result<()> {
    let stage = match track.dir {
        Direction::Tx => "TX received",
        Direction::Rx => {
            track.last_rx = sample.host_mono_ns;
            "RX queued"
        }
    };
    log.entry(format_args!("{stage} {} {} {}", sample.generation, sample.host_mono_ns, track.ch.name),
              &sample.data)?;
    Ok(())
}

fn record_failures(board: &Board, log: &mut Log, generation: u32, tracks: &[Track], stopping: bool) -> Result<()> {
    for f in board.take_rx_failures(generation) {
        if stopping && !tracks.iter().any(|t| t.ch.name == f.name && t.last_rx >= f.queued_ns) {
            continue;
        }
        log.entry(format_args!("event {} write_failed {} {} {} {} {}",
                              f.failed_ns, f.generation, f.request, f.writer, f.name, f.queued_ns), &[])?;
    }
    Ok(())
}

fn record_state(log: &mut Log, state: trobot::State) -> Result<()> {
    log.entry(format_args!("event {} state {} {}", now_ns(), state.generation, state.online), &[])?;
    Ok(())
}

fn stream(
    mut board: Board, names: &[(Direction, &str)], raw: bool, count: Option<usize>, mut log: Option<Log>,
) -> Result<()> {
    listen_for_stop()?;
    let mut tracks = Vec::new();
    let mut generation = None;
    let mut reload = true;
    let mut seen = 0;
    let mut start = 0;
    let mut line = String::new();
    let mut stdout = io::stdout().lock();
    let mut stats_at = Instant::now();
    while running(count, seen) {
        if reload {
            reload = false;
            generation = match catalog(&board, names, raw, &mut log, &mut tracks) {
                Ok(id) => Some(id),
                Err(e) if matches!(e.downcast_ref(), Some(trobot::Error::Offline | trobot::Error::Disconnected)) => None,
                Err(e) => return Err(e),
            };
            stats_at = Instant::now();
        }
        if let Some(log) = &mut log && generation.is_some() && Instant::now() >= stats_at {
            if board.state()?.online {
                counters(&board, log, &tracks, 0)?;
            }
            stats_at = Instant::now() + Duration::from_secs(1);
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        // 目录就绪前只等事件。
        let active = if generation.is_some() { tracks.as_mut_slice() } else { &mut [] };
        match next(&mut board, active, start, deadline)? {
            None => continue,
            Some(Update::Event(Event::WriteFailed { request, handle, .. })) => {
                eprintln!("write failed: request={request} handle={handle}");
            }
            Some(Update::Event(Event::State(state))) => {
                let uid = display::uid(&board.uid());
                if state.online {
                    eprintln!("{uid} online");
                } else if board.generation() == Err(trobot::Error::Disconnected) {
                    eprintln!("trobotd disconnected, waiting to reconnect to {uid}");
                } else {
                    eprintln!("{uid} offline, waiting for the same board to reconnect");
                }
                if let Some(log) = &mut log {
                    if !state.online {
                        let old = state.generation.checked_sub(1).ok_or(trobot::Error::Protocol)?;
                        // 事件优先于数据被轮询，先写完同代的 RX，再记失败与离线。
                        for track in tracks.iter_mut().filter(|t| t.dir == Direction::Rx) {
                            while running(count, seen) {
                                let Some(sample) = track.rx.take_recorded(old) else { break };
                                record_sample(log, track, sample)?;
                                seen += 1;
                            }
                        }
                        record_failures(&board, log, old, &tracks, !running(count, seen))?;
                    }
                    record_state(log, state)?;
                }
                generation = None;
                reload = state.online && state == board.state()?;
            }
            Some(Update::Sample(i, sample)) => {
                start = i + 1;
                let track = &mut tracks[i];
                if track.waiting || sample.is_none() {
                    match refresh(&board, track, raw, &mut log, generation.unwrap()) {
                        Ok(()) => {}
                        Err(e) if matches!(e.downcast_ref(), Some(trobot::Error::Offline | trobot::Error::Disconnected)) => {
                            generation = None;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
                let Some(sample) = sample else { continue };
                if Some(sample.generation) != generation {
                    eprintln!("dropped sample during reconnect");
                    if let Some(log) = &mut log {
                        log.entry(format_args!("event {} dropped {} {}", now_ns(), sample.generation, track.ch.name), &[])?;
                    }
                    continue;
                }
                if sample.data.len() != usize::from(track.ch.size) {
                    return Err(trobot::Error::Protocol.into());
                }
                if let Some(log) = &mut log {
                    record_sample(log, track, sample)?;
                } else {
                    display::payload(&mut line, &track.fields, &sample.data);
                    write_sample(&mut stdout, format_args!("{} {} {line}", track.ch.name, sample.host_mono_ns))?;
                }
                seen += 1;
            }
        }
    }
    if let Some(log) = &mut log {
        if let Some(id) = generation {
            let through = if log.rx_failures {
                tracks.iter().map(|t| t.last_rx).max().unwrap_or(0)
            } else {
                0
            };
            let state = board.state()?;
            let online = state.online && state.generation == id && counters(&board, log, &tracks, through)?;
            record_failures(&board, log, id, &tracks, true)?;
            // 离线时 STATS 可能先返回 OFFLINE，随后才收到同一轮的 STATE。
            if through != 0 && !online {
                let Event::State(state) = block_on(board.event())? else {
                    return Err(trobot::Error::Protocol.into());
                };
                record_state(log, state)?;
            }
        }
        log.entry(format_args!("end {seen}"), &[])?;
    }
    for track in tracks {
        block_on(track.rx.close())?;
    }
    Ok(())
}
