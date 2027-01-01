use std::future::poll_fn;
use std::task::Poll::{Pending, Ready};
use trobot_protocol::trobot::{self, Board, Error, Event, Mode, Receiver, Result};

trobot::wire! {
    struct Drive {
        sample_us: u32,
        speed: [f32; 4],
    }
}

type Command = [f32; 3];

async fn next(
    board: &mut Board, drive: &mut Receiver<Drive>, mut observer: Option<&mut Receiver<Command>>,
) -> Result<()> {
    poll_fn(|cx| {
        if let Ready(event) = board.poll_event(cx) {
            let Event::State(state) = event? else { return Ready(Err(Error::Offline)) };
            if observer.is_none() {
                return Ready(Err(Error::Offline));
            }
            println!("generation={} online={}", state.generation, state.online);
        } else if let Some(cmd) = &mut observer && let Ready(sample) = cmd.poll_sample(cx) {
            let cmd = sample?.ok_or(Error::Invalidated)?;
            println!("cmd {} {:?}", cmd.host_mono_ns, cmd.data);
        } else if let Ready(sample) = drive.poll_sample(cx) {
            let sample = sample?.ok_or(Error::Invalidated)?;
            let Drive { sample_us, speed } = sample.data;
            println!("drive {} sample_us={sample_us} speed={speed:?}", sample.host_mono_ns);
        } else {
            return Pending;
        }
        Ready(Ok(()))
    }).await
}

async fn peer(watch: bool) -> Result<()> {
    let mut board = trobot::open("chassis").await?;
    if watch {
        let mut cmd = board.observer::<Command>("cmd", Mode::Queue).await?;
        let mut drive = board.receiver::<Drive>("drive").await?;
        loop {
            next(&mut board, &mut drive, Some(&mut cmd)).await?;
        }
    }

    let mut cmd = board.sender::<Command>("cmd").await?;
    let mut drive = board.receiver::<Drive>("drive").await?;
    cmd.send(&[1.0, 0.0, -0.5]).await?;
    for _ in 0..3 {
        next(&mut board, &mut drive, None).await?;
    }
    cmd.close().await?;
    drive.close().await
}

pub fn main() -> std::result::Result<(), String> {
    let watch = match std::env::args().nth(1).as_deref() {
        Some("watch") => true,
        Some("control") => false,
        _ => return Err("expected watch or control".into()),
    };
    trobot::block_on(peer(watch)).map_err(|e| e.to_string())
}
