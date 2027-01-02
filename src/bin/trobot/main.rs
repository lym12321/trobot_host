mod bench;
#[cfg(target_os = "linux")]
mod daemon;
mod display;
mod log;
mod send;

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use trobot_protocol::device::Message;
use trobot_protocol::device::direct::{Port, Result};
use trobot_protocol::device::discovery::{Board, Channel, Direction, Discovery, Progress, RAW_ID, Raw, parse_uid};

fn usage() -> String {
    #[cfg(target_os = "linux")]
    let start = "With trobotd running, try:
  trobot list
  trobot channels --schema
  trobot stats

For a board publishing drive and receiving cmd:
  trobot recv drive --count 3
  trobot send cmd vx=0 vy=0 rotate=0

With one online board, omit BOARD. With several, use a name or UID:
  trobot channels chassis
  trobot recv chassis/drive
  trobot send --board chassis 0100ff

trobot COMMAND                       Share devices through trobotd
  observe [BOARD/]CHANNEL [--raw] [--count N]   watch queued RX commands
  record [BOARD] (--all | tx:NAME rx:NAME ...) [--output FILE] [--count N]
";
    #[cfg(not(target_os = "linux"))]
    let start = "With USB Bulk (--features usb), try:
  trobot list
  trobot channels --schema

With a serial port, try:
  trobot COM10
  trobot COM10 stats
";
    format!("{start}
trobot --usb [COMMAND]               Direct USB Bulk
trobot [--serial] PORT [--baud RATE] [COMMAND]
trobot replay FILE [--schema]         Decode recorded fields with --schema

Commands:
  list
  channels [BOARD] [--schema]
  recv [--board BOARD] [--count N]      print one message per line in hex
  send [--board BOARD] HEX              send one message, e.g. 0100ff
  recv [BOARD/]CHANNEL [--raw] [--count N]   print board output (alias: echo)
  send [BOARD/]CHANNEL (FIELD=VALUE ... | --raw HEX)   send board input (RX)
  bench [--seconds N]                   direct, both directions (default 5 s each)
  bench [BOARD/]CHANNEL [--seconds N]   receive throughput (default 5 s)
  bench --upload [--seconds N]          direct, host to board only
  stats [BOARD]

PORT is a COM port or a device path. Default handshake tries 2000000 then 115200.
BOARD is a name or a 24-digit hexadecimal UID.")
}

enum Command<'a> {
    List,
    Channels { board: Option<&'a str>, schema: bool },
    Stats(Option<&'a str>),
    Read { board: Option<&'a str>, count: Option<usize> },
    Write { board: Option<&'a str>, data: Vec<u8> },
    Bench { board: Option<&'a str>, name: &'a str, duration: Duration },
    Bandwidth { duration: Duration, upload_only: bool },
    Send { board: Option<&'a str>, name: &'a str, args: &'a [&'a str] },
    Watch { board: Option<&'a str>, name: &'a str, dir: Direction, count: Option<usize>, raw: bool },
}

fn parse<'a>(args: &'a [&'a str]) -> Result<Command<'a>> {
    match args {
        ["list"] => Ok(Command::List),
        [] | ["--schema"] => Ok(Command::Channels { board: None, schema: true }),
        ["channels"] | ["channels", "--schema"] => {
            Ok(Command::Channels { board: None, schema: args.len() == 2 })
        }
        ["channels", board] | ["channels", board, "--schema"] => {
            Ok(Command::Channels { board: Some(board), schema: args.len() == 3 })
        }
        ["stats"] => Ok(Command::Stats(None)),
        ["stats", board] => Ok(Command::Stats(Some(board))),
        ["recv", "--board", board, options @ ..] => recv_bytes(Some(board), options),
        ["recv", options @ ..] if options.first().is_none_or(|s| s.starts_with('-')) => {
            recv_bytes(None, options)
        }
        ["send", "--board", board, hex] => {
            Ok(Command::Write { board: Some(board), data: send::hex(hex)? })
        }
        ["send", "--board", ..] => Err("expected send --board BOARD HEX".into()),
        ["send", hex] => Ok(Command::Write { board: None, data: send::hex(hex)? }),
        ["bench"] | ["bench", "--seconds", ..] => {
            Ok(Command::Bandwidth { duration: bench_duration(&args[1..])?, upload_only: false })
        }
        [op @ ("recv" | "echo" | "observe" | "send" | "bench"), path, options @ ..] => {
            let (board, name) = match path.split_once('/') {
                Some((board, name)) => (Some(board), name),
                None => (None, *path),
            };
            if board == Some("") || name.is_empty() || name.contains('/') {
                return Err("expected BOARD/CHANNEL".into());
            }
            if *op == "bench" {
                let duration = bench_duration(options)?;
                if *path == "--upload" {
                    return Ok(Command::Bandwidth { duration, upload_only: true });
                }
                return Ok(Command::Bench { board, name, duration });
            }
            if *op == "send" {
                return Ok(Command::Send { board, name, args: options });
            }
            let dir = if *op == "observe" { Direction::Rx } else { Direction::Tx };
            let mut count = None;
            let mut raw = false;
            let mut opts = options.iter();
            while let Some(&flag) = opts.next() {
                match flag {
                    "--count" if count.is_none() => count = Some(parse_count(opts.next().copied())?),
                    "--raw" if !raw => raw = true,
                    _ => return Err(format!("unexpected argument {flag}").into()),
                }
            }
            Ok(Command::Watch { board, name, dir, count, raw })
        }
        _ => Err(usage().into()),
    }
}

fn recv_bytes<'a>(board: Option<&'a str>, options: &[&str]) -> Result<Command<'a>> {
    let count = match options {
        [] => None,
        ["--count", n] => Some(parse_count(Some(n))?),
        _ => return Err("expected recv [--board BOARD] [--count N]".into()),
    };
    Ok(Command::Read { board, count })
}

fn bench_duration(options: &[&str]) -> Result<Duration> {
    let seconds = match options {
        [] => 5,
        ["--seconds", n] => n.parse::<u32>().ok().filter(|&n| n > 0)
            .ok_or("--seconds requires a positive integer")?,
        _ => return Err("expected bench [BOARD/CHANNEL | CHANNEL | --upload] [--seconds N]".into()),
    };
    Ok(Duration::from_secs(seconds.into()))
}

fn parse_count(arg: Option<&str>) -> Result<usize> {
    arg.and_then(|s| s.parse().ok()).filter(|&n| n > 0)
        .ok_or_else(|| "--count requires a positive integer".into())
}

static STOP: AtomicBool = AtomicBool::new(false);

fn listen_for_stop() -> io::Result<()> {
    extern "C" fn stop(_: i32) {
        STOP.store(true, Ordering::Relaxed);
    }
    unsafe extern "C" {
        fn signal(number: i32, handler: extern "C" fn(i32)) -> usize;
    }
    // SIGINT. 在读取循环里退订，信号处理器只置位。
    if unsafe { signal(2, stop) } == usize::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn running(count: Option<usize>, seen: usize) -> bool {
    count.is_none_or(|n| seen < n) && !STOP.load(Ordering::Relaxed)
}

fn write_sample(out: &mut impl Write, line: std::fmt::Arguments<'_>) -> io::Result<()> {
    match writeln!(out, "{line}") {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
            STOP.store(true, Ordering::Relaxed);
            Ok(())
        }
        result => result,
    }
}

fn direct_channel<'a>(board: &'a Board, dir: Direction, name: &str) -> Result<&'a Channel> {
    board.channels(dir).iter().find(|ch| ch.name == name).ok_or_else(|| {
        let other = board.channels(opposite(dir)).iter().any(|ch| ch.name == name);
        format!("{}: {}", board.name, display::missing_channel(dir, name, other)).into()
    })
}

fn opposite(dir: Direction) -> Direction {
    match dir {
        Direction::Tx => Direction::Rx,
        Direction::Rx => Direction::Tx,
    }
}

fn read_bytes(count: Option<usize>, mut next: impl FnMut(&mut String) -> Result<bool>) -> Result<()> {
    listen_for_stop()?;
    let mut stdout = io::stdout().lock();
    let mut line = String::new();
    let mut seen = 0;
    while running(count, seen) {
        if next(&mut line)? {
            write_sample(&mut stdout, format_args!("{line}"))?;
            seen += 1;
        }
    }
    Ok(())
}

fn raw_mode(port: &mut Port, scan: &mut Discovery, action: Raw) -> Result<()> {
    use trobot_protocol::device::Error;
    let mut query = scan.raw(action);
    port.query("raw", query.request(), 2, |msg| match query.receive(msg) {
        Err(Error::Status(3)) => Ok(Progress::Ready(Err("board has no bridge::on_receive callback".into()))),
        Err(Error::Status(7)) => Ok(Progress::Ready(Err("raw messages require updated Bridge firmware".into()))),
        Ok(Progress::Ready(())) => Ok(Progress::Ready(Ok(()))),
        Ok(_) => Ok(Progress::Ignored),
        Err(e) => Err(e),
    })?.ok_or("missing RAW acknowledgement")?
}

fn direct_send(port: &mut Port, scan: &mut Discovery, ch: Option<&Channel>, payload: &[u8]) -> Result<()> {
    let before = port.stats(scan)?;
    let (id, name) = if let Some(ch) = ch {
        (ch.id, ch.name.as_str())
    } else {
        raw_mode(port, scan, Raw::Write)?;
        raw_mode(port, scan, Raw::Listen)?;
        (RAW_ID, "raw")
    };
    port.send(Message { id, payload })?;
    if ch.is_none() {
        // 退订确认前排空板端已提交的回复，直连命令退出后无法再共享本次会话。
        let mut stop = scan.raw(Raw::Stop);
        let mut line = String::new();
        port.query("raw stop", stop.request(), 2, |msg| {
            if msg.id == RAW_ID {
                display::payload(&mut line, &[], msg.payload);
                println!("{line}");
            }
            stop.receive(msg)
        })?;
    }
    let after = port.stats(scan).map_err(|e| format!("write unconfirmed: {e}"))?;
    if after.sessions != before.sessions || after.rx_accepted.wrapping_sub(before.rx_accepted) != 1 {
        return Err(format!("{name}: expected one new RX message, check board stats").into());
    }
    println!("{name}  {} B  rx_accepted={}", payload.len(), after.rx_accepted);
    Ok(())
}

fn direct(path: &str, args: &[&str]) -> Result<()> {
    let (baud, args) = match args {
        ["--baud", rate, rest @ ..] if path != "--usb" => (Some(rate.parse()?), rest),
        _ => (None, args),
    };
    let command = parse(args)?;
    let expected = match command {
        Command::Watch { dir: Direction::Rx, .. } => return Err("observe requires trobotd".into()),
        Command::List | Command::Bandwidth { .. } => None,
        Command::Channels { board, .. } | Command::Stats(board) | Command::Watch { board, .. }
        | Command::Read { board, .. } | Command::Write { board, .. }
        | Command::Send { board, .. } | Command::Bench { board, .. } => board,
    };
    let (mut port, mut scan, board) = match baud {
        Some(rate) => Port::open_at(path, rate)?,
        None => Port::open(path)?,
    };
    let uid = display::uid(&board.uid);
    if let Some(target) = expected && target != board.name && parse_uid(target) != Some(board.uid) {
        return Err(format!("expected {target}, connected to {} ({uid})", board.name).into());
    }
    if matches!(command, Command::List | Command::Channels { board: None, .. }) {
        println!("{}  {uid}  {} B", board.name, board.max_payload);
    }
    match command {
        Command::List => return Ok(()),
        Command::Channels { schema, .. } => {
            if board.tx.is_empty() && board.rx.is_empty() {
                display::empty_channels();
            }
            for dir in [Direction::Tx, Direction::Rx] {
                for ch in board.channels(dir) {
                    display::channel(dir, ch);
                    if schema {
                        display::schema(&port.schema(&mut scan, dir, ch)?);
                    }
                }
            }
        }
        Command::Stats(_) => {
            let stats = port.stats(&mut scan)?;
            if io::stdout().is_terminal() {
                display::stats(&board.uid, &stats);
            } else {
                println!("{stats:?}");
            }
        }
        Command::Bench { name, duration, .. } => bench::direct(&mut port, &mut scan, &board, name, duration)?,
        Command::Bandwidth { duration, upload_only } => {
            bench::bandwidth(&mut port, &mut scan, &board, duration, upload_only)?;
        }
        Command::Write { data, .. } => {
            if data.len() > board.max_payload as usize {
                return Err(format!("expected at most {} bytes", board.max_payload).into());
            }
            direct_send(&mut port, &mut scan, None, &data)?;
        }
        Command::Read { count, .. } => {
            raw_mode(&mut port, &mut scan, Raw::Listen)?;
            let result = read_bytes(count, |line| {
                let sample = port.wait(|msg| {
                    if msg.id != RAW_ID || msg.payload.len() > board.max_payload as usize {
                        return Ok(Progress::Ignored);
                    }
                    display::payload(line, &[], msg.payload);
                    Ok(Progress::Ready(()))
                })?;
                Ok(matches!(sample, Progress::Ready(())))
            });
            let stop = raw_mode(&mut port, &mut scan, Raw::Stop);
            result?;
            stop?;
        }
        Command::Send { name, args, .. } => {
            let ch = direct_channel(&board, Direction::Rx, name)?;
            let payload = send::encode(ch, args, || port.schema(&mut scan, Direction::Rx, ch))?;
            direct_send(&mut port, &mut scan, Some(ch), &payload)?;
        }
        Command::Watch { name, dir, raw, count, .. } => {
            let ch = direct_channel(&board, dir, name)?;
            let fields = if raw { Vec::new() } else { port.schema(&mut scan, dir, ch)? };
            listen_for_stop()?;
            let mut sub = scan.subscription(ch, true);
            port.query("subscribe", sub.request(), 2, |msg| sub.receive(msg))?;
            let mut seen = 0;
            let mut line = String::new();
            let mut stdout = io::stdout().lock();
            let result = (|| -> Result<()> {
                while running(count, seen) {
                    let sample = port.wait(|msg| {
                        if msg.id != ch.id || msg.payload.len() != usize::from(ch.size) {
                            return Ok(Progress::Ignored);
                        }
                        display::payload(&mut line, &fields, msg.payload);
                        Ok(Progress::Ready(()))
                    })?;
                    if let Progress::Ready(()) = sample {
                        write_sample(&mut stdout, format_args!("{name} {line}"))?;
                        seen += 1;
                    }
                }
                Ok(())
            })();
            let mut unsub = scan.subscription(ch, false);
            let ack = port.query("unsubscribe", unsub.request(), 2, |msg| unsub.receive(msg));
            result?;
            ack?;
        }
    }
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if args.is_empty() || args.iter().any(|&arg| matches!(arg, "--help" | "-h")) {
        println!("{}", usage());
        return Ok(());
    }
    match args.as_slice() {
        ["replay", file] => log::replay(file, false),
        ["replay", file, "--schema"] => log::replay(file, true),
        #[cfg(target_os = "linux")]
        ["record", rest @ ..] => daemon::record(rest),
        ["--usb", rest @ ..] => direct("--usb", rest),
        ["--serial", path, rest @ ..] if !path.starts_with('-') => direct(path, rest),
        #[cfg(windows)]
        [path, rest @ ..] if path.starts_with(r"\\.\") || path.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("COM")) => {
            direct(path, rest)
        }
        #[cfg(windows)]
        [cmd, ..] if !cmd.starts_with('-') => direct("--usb", &args),
        #[cfg(target_os = "linux")]
        [path, rest @ ..] if path.starts_with('/') => direct(path, rest),
        #[cfg(target_os = "linux")]
        rest => daemon::run(parse(rest)?),
        #[cfg(not(target_os = "linux"))]
        _ => Err("select a COM port or --usb, see trobot --help".into()),
    }
}

fn main() -> std::process::ExitCode {
    if let Err(error) = run() {
        eprintln!("trobot: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[test]
fn raw_messages_and_channels_have_distinct_targets() {
    assert!(matches!(parse(&["send", "fe00"]), Ok(Command::Write { board: None, data }) if data == [0xfe, 0]));
    assert!(matches!(parse(&["send", "fe00", "--raw", "01"]),
                     Ok(Command::Send { name: "fe00", args: ["--raw", "01"], .. })));
    assert!(matches!(parse(&["recv", "drive", "--count", "2"]),
                     Ok(Command::Watch { name: "drive", dir: Direction::Tx, count: Some(2), .. })));
    assert!(matches!(parse(&["recv", "--board", "drive", "--count", "2"]),
                     Ok(Command::Read { board: Some("drive"), count: Some(2) })));
    assert!(parse(&["send", "--board", "drive"]).is_err());
    assert!(parse(&["recv", "--count", "0"]).is_err());
}

#[test]
fn echo_watches_a_channel_and_raw_io_uses_send_recv() {
    assert!(matches!(parse(&["echo", "chassis/drive", "--raw", "--count", "2"]),
                     Ok(Command::Watch { board: Some("chassis"), name: "drive", dir: Direction::Tx,
                                         raw: true, count: Some(2) })));
    assert!(parse(&["read"]).is_err());
    assert!(parse(&["read", "chassis"]).is_err());
    assert!(parse(&["write", "0100ff"]).is_err());
    assert!(parse(&["write", "chassis", "0100ff"]).is_err());
}
