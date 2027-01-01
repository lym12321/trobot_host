use trobot_protocol::device::direct::{Port, Result};
use trobot_protocol::device::discovery::{Direction, Field};

fn print_device(name: &str, uid: &[u8; 12]) {
    print!("{name}  ");
    for word in uid.chunks_exact(4) {
        print!("{:08X}", u32::from_le_bytes(word.try_into().unwrap()));
    }
}

fn print_fields(fields: &[Field]) {
    if fields.is_empty() {
        println!("  NO_SCHEMA");
    }
    for field in fields {
        let kind = format!("{:?}", field.kind).to_ascii_lowercase();
        print!("  +{}  {}  {kind}", field.offset, field.name);
        if field.count > 1 {
            print!("[{}]", field.count);
        }
        println!();
    }
}

#[cfg(target_os = "linux")]
async fn inspect(show_schema: bool) -> Result<()> {
    use trobot_protocol::trobot;
    for dev in trobot::list().await? {
        print_device(&dev.name, &dev.uid);
        if !dev.online {
            println!("  offline");
            continue;
        }
        let board = trobot::open_uid(&dev.uid).await?;
        println!("  generation={}", board.state()?.generation);
        for (dir, label) in [(Direction::Tx, "TX"), (Direction::Rx, "RX")] {
            for ch in board.channels(dir).await? {
                println!("{label} {}  {}  {} B", ch.id, ch.name, ch.size);
                if show_schema {
                    print_fields(&board.schema(dir, &ch).await?);
                }
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("expected a serial port, --usb or --daemon (Linux)")?;
    let mut show_schema = false;
    let mut baud = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--schema" if !show_schema => show_schema = true,
            "--baud" if baud.is_none() && !path.starts_with('-') => {
                baud = Some(args.next().ok_or("missing baud rate")?.parse()?);
            }
            _ => return Err(format!("unexpected argument {arg}").into()),
        }
    }
    if path == "--daemon" {
        #[cfg(target_os = "linux")]
        return trobot_protocol::trobot::block_on(inspect(show_schema));
        #[cfg(not(target_os = "linux"))]
        return Err("--daemon requires Linux".into());
    }
    let (mut port, mut scan, board) = match baud {
        Some(rate) => Port::open_at(&path, rate)?,
        None => Port::open(&path)?,
    };
    print_device(&board.name, &board.uid);
    println!("  {} B", board.max_payload);
    for (dir, label, channels) in [(Direction::Tx, "TX", board.tx), (Direction::Rx, "RX", board.rx)] {
        for ch in channels {
            println!("{label} {}  {}  {} B", ch.id, ch.name, ch.size);
            if !show_schema {
                continue;
            }
            print_fields(&port.schema(&mut scan, dir, &ch)?);
        }
    }
    Ok(())
}
