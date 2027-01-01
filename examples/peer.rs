#[cfg(target_os = "linux")]
#[path = "common/peer.rs"]
mod peer;

#[cfg(target_os = "linux")]
use peer::main;

#[cfg(not(target_os = "linux"))]
fn main() -> Result<(), &'static str> {
    Err("peer requires Linux and trobotd. Use discover or exchange for direct access.")
}
