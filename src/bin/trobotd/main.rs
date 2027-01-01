#[cfg(target_os = "linux")]
#[path = "server.rs"]
mod server;

#[cfg(target_os = "linux")]
use server::main;

#[cfg(not(target_os = "linux"))]
fn main() -> Result<(), &'static str> {
    Err("trobotd requires Linux. Use trobot --usb or trobot --serial PORT for direct access.")
}
