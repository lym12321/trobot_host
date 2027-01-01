use std::ffi::c_int;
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
    lock.try_lock()?;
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
