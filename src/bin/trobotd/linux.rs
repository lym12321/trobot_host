use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use trobot_protocol::ipc;

const SOL_SOCKET: c_int = 1;
const SO_PEERCRED: c_int = 17;

unsafe extern "C" {
    fn poll(fds: *mut PollFd, n: usize, timeout_ms: c_int) -> c_int;
    fn geteuid() -> u32;
    fn getsockopt(fd: c_int, level: c_int, opt: c_int, cred: *mut [u32; 3], len: *mut u32) -> c_int;
}

pub fn listen() -> io::Result<(UnixListener, File)> {
    let path = ipc::socket_path()?;
    let dir = path.parent().unwrap();
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let info = dir.symlink_metadata()?;
    if !info.is_dir() || info.uid() != unsafe { geteuid() } || info.mode() & 0o777 != 0o700 {
        return Err(io::Error::other("expected a private trobot directory (0700)"));
    }
    // 锁随进程退出释放。只有拿到锁的实例才能清理上次退出留下的 socket。
    let lock = File::open(dir)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(io::Error::other("already running, use 'trobot list'"));
        }
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_socket()) {
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((listener, lock))
}

pub fn same_user(socket: &UnixStream) -> bool {
    // Linux ucred 依次为 pid、uid、gid。
    let mut cred = [0; 3];
    let mut len = size_of_val(&cred) as u32;
    unsafe {
        getsockopt(socket.as_raw_fd(), SOL_SOCKET, SO_PEERCRED, &mut cred, &mut len) == 0
            && cred[1] == geteuid()
    }
}

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;

#[repr(C)]
pub struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

impl PollFd {
    pub fn new(fd: &impl AsRawFd, writing: bool) -> Self {
        let events = if writing { POLLIN | POLLOUT } else { POLLIN };
        Self { fd: fd.as_raw_fd(), events, revents: 0 }
    }

    pub fn readable(&self) -> bool {
        self.revents & POLLIN != 0
    }

    pub fn writable(&self) -> bool {
        self.revents & POLLOUT != 0
    }

    pub fn failed(&self) -> bool {
        self.revents & !(POLLIN | POLLOUT) != 0
    }
}

pub fn wait(fds: &mut [PollFd], timeout_ms: i32) -> io::Result<()> {
    // poll 只在调用期间访问整段连续的 pollfd 数组。
    if unsafe { poll(fds.as_mut_ptr(), fds.len(), timeout_ms) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

type Ptr = *mut c_void;

#[link(name = "libudev.so.1", modifiers = "+verbatim")]
unsafe extern "C" {
    fn udev_new() -> Ptr;
    fn udev_unref(ctx: Ptr) -> Ptr;
    fn udev_monitor_new_from_netlink(ctx: Ptr, name: *const c_char) -> Ptr;
    fn udev_monitor_unref(monitor: Ptr) -> Ptr;
    fn udev_monitor_filter_add_match_subsystem_devtype(monitor: Ptr, subsystem: *const c_char,
                                                       devtype: *const c_char) -> c_int;
    fn udev_monitor_enable_receiving(monitor: Ptr) -> c_int;
    fn udev_monitor_get_fd(monitor: Ptr) -> c_int;
    fn udev_monitor_receive_device(monitor: Ptr) -> Ptr;
    fn udev_device_get_action(device: Ptr) -> *const c_char;
    fn udev_device_unref(device: Ptr) -> Ptr;
}

pub struct Monitor {
    ctx: Ptr,
    monitor: Ptr,
}

impl Monitor {
    pub fn new() -> io::Result<Self> {
        if !std::path::Path::new("/run/udev/control").exists() {
            return Err(io::Error::other("udev is unavailable"));
        }
        // udev 在处理完权限规则、创建设备节点后发事件。monitor 借用 ctx。
        unsafe {
            let ctx = udev_new();
            if ctx.is_null() {
                return Err(io::Error::last_os_error());
            }
            let monitor = udev_monitor_new_from_netlink(ctx, c"udev".as_ptr());
            let source = Self { ctx, monitor };
            if monitor.is_null() {
                return Err(io::Error::last_os_error());
            }
            for subsystem in [c"usb", c"tty"] {
                let rc = udev_monitor_filter_add_match_subsystem_devtype(monitor, subsystem.as_ptr(), std::ptr::null());
                if rc < 0 {
                    return Err(io::Error::from_raw_os_error(-rc));
                }
            }
            let rc = udev_monitor_enable_receiving(monitor);
            if rc < 0 {
                return Err(io::Error::from_raw_os_error(-rc));
            }
            Ok(source)
        }
    }

    pub fn changed(&mut self, fd: &PollFd) -> io::Result<bool> {
        if fd.failed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if !fd.readable() {
            return Ok(false);
        }
        let mut changed = false;
        loop {
            // 非阻塞读取，同一批 USB 接口和 tty 事件只触发一次发现。
            unsafe {
                let device = udev_monitor_receive_device(self.monitor);
                if device.is_null() {
                    let e = io::Error::last_os_error();
                    return match e.kind() {
                        io::ErrorKind::WouldBlock => Ok(changed),
                        io::ErrorKind::Interrupted => continue,
                        _ => Err(e),
                    };
                }
                let action = udev_device_get_action(device);
                if !action.is_null() {
                    changed |= matches!(CStr::from_ptr(action).to_bytes(), b"add" | b"remove" | b"change");
                }
                udev_device_unref(device);
            }
        }
    }
}

impl AsRawFd for Monitor {
    fn as_raw_fd(&self) -> c_int {
        unsafe { udev_monitor_get_fd(self.monitor) }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        unsafe {
            udev_monitor_unref(self.monitor);
            udev_unref(self.ctx);
        }
    }
}
