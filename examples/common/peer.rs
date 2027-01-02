use std::future::poll_fn;
use std::task::Poll::{Pending, Ready};
use trobot_protocol::trobot::{self, Board, Error, Event, Subscription};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

trobot::wire! {
    struct Drive {
        sample_us: u32,
        speed: [f32; 4],
    }
}

type Command = [f32; 3];

async fn next(
    board: &mut Board, drive: &mut Subscription<Drive>, mut observer: Option<&mut Subscription<Command>>,
) -> Result<()> {
    poll_fn(|cx| {
        if let Ready(event) = board.poll_event(cx) {
            match event? {
                Event::WriteFailed { request, .. } => {
                    return Ready(Err(format!("cmd request {request} failed").into()));
                }
                Event::State(_) if observer.is_none() => {
                    board.generation()?;
                    return Ready(Err("device session changed".into()));
                }
                Event::State(state) if state.online => println!("chassis online"),
                Event::State(_) => {
                    if let Err(reason) = board.generation() {
                        eprintln!("{reason}, waiting for feedback");
                    }
                }
            }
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
        let mut cmd = board.observe::<Command>("cmd", 32).await?;
        let mut drive = board.subscribe::<Drive>("drive").await?;
        loop {
            next(&mut board, &mut drive, Some(&mut cmd)).await?;
        }
    }

    let mut cmd = board.publisher::<Command>("cmd").await?;
    let mut drive = board.subscribe::<Drive>("drive").await?;
    cmd.publish(&[1.0, 0.0, -0.5]).await?;
    for _ in 0..3 {
        next(&mut board, &mut drive, None).await?;
    }
    cmd.close().await?;
    drive.close().await?;
    Ok(())
}

pub fn main() -> std::result::Result<(), String> {
    let watch = match std::env::args().nth(1).as_deref() {
        Some("watch") => true,
        Some("control") => false,
        _ => return Err("expected watch or control".into()),
    };
    trobot::block_on(peer(watch)).map_err(|e| e.to_string())
}
