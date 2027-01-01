use trobot_protocol::device::direct::{Port, Result};
use trobot_protocol::device::Message;
use trobot_protocol::device::discovery::{Direction, Progress};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (mut port, mut scan, board) = match args.as_slice() {
        [path] => Port::open(path)?,
        [path, flag, rate] if flag == "--baud" && !path.starts_with('-') => Port::open_at(path, rate.parse()?)?,
        _ => return Err("expected a serial port [--baud RATE] or --usb".into()),
    };
    let drive = board.channel(Direction::Tx, "drive", 20).ok_or("expected TX drive (20 B)")?;
    let cmd = board.channel(Direction::Rx, "cmd", 12).ok_or("expected RX cmd (12 B)")?;

    let mut subscribe = scan.subscription(drive, true);
    port.query("subscribe", subscribe.request(), 2, |msg| subscribe.receive(msg))?;

    let command = [1.0, 0.0, -0.5].map(f32::to_le_bytes);
    port.send(Message { id: cmd.id, payload: command.as_flattened() })?;
    for _ in 0..3 {
        let sample = port.wait(|msg| {
            if msg.id != drive.id {
                return Ok(Progress::Ignored);
            }
            let ([time, a, b, c, d], []) = msg.payload.as_chunks::<4>() else {
                return Ok(Progress::Ignored);
            };
            let speed = [*a, *b, *c, *d].map(f32::from_le_bytes);
            Ok(Progress::Ready((u32::from_le_bytes(*time), speed)))
        })?;
        let Progress::Ready((sample_us, speed)) = sample else {
            return Err("drive timed out".into());
        };
        println!("drive sample_us={sample_us} speed={speed:?}");
    }

    let mut unsubscribe = scan.subscription(drive, false);
    port.query("unsubscribe", unsubscribe.request(), 2, |msg| unsubscribe.receive(msg))?;
    println!("{:?}", port.stats(&mut scan)?);
    Ok(())
}
