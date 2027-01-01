use super::{Baud, SERIAL_LIMIT};
use super::discovery::Discovery;
use std::ffi::{c_int, c_ulong};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const O_NOCTTY: c_int = 0o400;
const O_NONBLOCK: c_int = 0o4000;
const TCGETS: c_ulong = 0x5401;
const TCSETS: c_ulong = 0x5402;
const FIONBIO: c_ulong = 0x5421;
const TCIFLUSH: c_int = 0;
const CS8: u32 = 0x30;
const CREAD: u32 = 0x80;
const HUPCL: u32 = 0x400;
const CLOCAL: u32 = 0x800;
const VTIME: usize = 5;
const VMIN: usize = 6;

// Linux asm-generic/termbits.h 的内核布局，供 TCGETS 和 TCSETS 使用。
#[repr(C)]
#[derive(Default)]
pub(super) struct Termios {
    input: u32,
    output: u32,
    control: u32,
    local: u32,
    line: u8,
    cc: [u8; 19],
}

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn tcflush(fd: c_int, queue: c_int) -> c_int;
}

pub(super) fn settings(file: &File) -> io::Result<Termios> {
    let mut tty = Termios::default();
    if unsafe { ioctl(file.as_raw_fd(), TCGETS, &raw mut tty) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(tty)
}

/// 直连示例使用阻塞读，空闲 500 ms 后返回 0 字节。
pub fn open(path: &str) -> io::Result<(File, Discovery)> {
    open_at(path, Baud::default())
}

pub fn open_at(path: &str, baud: Baud) -> io::Result<(File, Discovery)> {
    let (file, scan) = open_nonblocking_at(path, baud)?;
    if unsafe { ioctl(file.as_raw_fd(), FIONBIO, &0 as *const c_int) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((file, scan))
}

/// 首次打开和重连都先独占端口，再配置为 115200 8N1、raw、无流控。
pub fn open_nonblocking(path: &str) -> io::Result<(File, Discovery)> {
    open_nonblocking_at(path, Baud::default())
}

pub fn open_nonblocking_at(path: &str, baud: Baud) -> io::Result<(File, Discovery)> {
    open_checked(path, baud, |_| Ok(()))
}

/// 自动挂载 CDC 时，先核对打开的设备，再修改串口状态或清空接收队列。
pub fn open_checked(
    path: &str, baud: Baud, verify: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<(File, Discovery)> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY | O_NONBLOCK)
        .open(path)?;
    file.try_lock()?;
    verify(&file)?;
    let fd = file.as_raw_fd();
    let mut tty = settings(&file)?;
    tty.input = 0;
    tty.output = 0;
    tty.local = 0;
    let speed = match baud {
        Baud::B115200 => 0x1002,
        Baud::B2000000 => 0x100b,
    };
    tty.control = (tty.control & HUPCL) | speed | CS8 | CREAD | CLOCAL;
    tty.cc[VMIN] = 0;
    tty.cc[VTIME] = 5;
    if unsafe { ioctl(fd, TCSETS, &raw const tty) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let scan = Discovery::fresh(SERIAL_LIMIT)?;
    // 丢弃本地残包。发送 HELLO 前由写入方先发 00 结束板端残包。
    if unsafe { tcflush(fd, TCIFLUSH) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((file, scan))
}

#[test]
fn default_pty_preserves_control_bytes() -> io::Result<()> {
    use std::ffi::{c_char, c_void};
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    use std::ptr::{null, null_mut};

    #[link(name = "util")]
    unsafe extern "C" {
        fn openpty(
            master: *mut c_int, slave: *mut c_int, name: *mut c_char,
            term: *const c_void, size: *const c_void,
        ) -> c_int;
    }

    let (mut master, mut slave) = (-1, -1);
    if unsafe { openpty(&mut master, &mut slave, null_mut(), null(), null()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // openpty 成功后，两个描述符各交给一个 File 管理。
    let mut master = unsafe { File::from_raw_fd(master) };
    let slave = unsafe { File::from_raw_fd(slave) };
    let (mut port, _) = open(&format!("/proc/self/fd/{}", slave.as_raw_fd()))?;
    const BYTES: &[u8] = b"\0\n\r\x11\x13\xff";
    let mut buf = [0; BYTES.len()];
    port.write_all(BYTES)?;
    master.read_exact(&mut buf)?;
    assert_eq!(buf, BYTES);
    master.write_all(BYTES)?;
    port.read_exact(&mut buf)?;
    assert_eq!(buf, BYTES);
    Ok(())
}
