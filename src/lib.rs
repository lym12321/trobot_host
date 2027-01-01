pub mod device;
pub mod ipc;
#[cfg(target_os = "linux")]
pub mod trobot;

fn valid_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}
