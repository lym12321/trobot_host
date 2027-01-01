use super::{Baud, SERIAL_LIMIT};
use super::discovery::Discovery;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;

#[repr(C)]
#[derive(Default)]
struct Dcb {
    length: u32,
    baud: u32,
    flags: u32,
    reserved: u16,
    xon_limit: u16,
    xoff_limit: u16,
    bits: u8,
    parity: u8,
    stop: u8,
    chars: [u8; 5],
    reserved1: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommState(port: *mut c_void, dcb: *mut Dcb) -> i32;
    fn SetCommState(port: *mut c_void, dcb: *const Dcb) -> i32;
    fn SetCommTimeouts(port: *mut c_void, timeouts: *const [u32; 5]) -> i32;
    fn PurgeComm(port: *mut c_void, flags: u32) -> i32;
}

pub fn open(path: &str) -> io::Result<(File, Discovery)> {
    open_at(path, Baud::default())
}

pub fn open_at(path: &str, baud: Baud) -> io::Result<(File, Discovery)> {
    let name = path.strip_prefix(r"\\.\").unwrap_or(path).to_ascii_uppercase();
    if !name.strip_prefix("COM").is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())) {
        return Err(io::Error::other("expected a COM port such as COM11"));
    }
    let file = OpenOptions::new().read(true).write(true).share_mode(0).open(format!(r"\\.\{name}"))?;
    let port = file.as_raw_handle();
    let mut dcb = Dcb { length: size_of::<Dcb>() as u32, ..Dcb::default() };
    if unsafe { GetCommState(port, &mut dcb) } == 0 {
        return Err(io::Error::last_os_error());
    }
    dcb.baud = baud.rate();
    dcb.flags = 1 | (1 << 4) | (1 << 12); // binary, DTR_ENABLE, RTS_ENABLE
    dcb.bits = 8;
    dcb.parity = 0;
    dcb.stop = 0;
    // 有数据立即返回，空闲最多等 500 ms。写超时同为 500 ms。
    let timeouts = [u32::MAX, u32::MAX, 500, 0, 500];
    const PURGE_RXCLEAR: u32 = 8;
    unsafe {
        if SetCommState(port, &dcb) == 0 || SetCommTimeouts(port, &timeouts) == 0
            || PurgeComm(port, PURGE_RXCLEAR) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((file, Discovery::fresh(SERIAL_LIMIT)?))
}
