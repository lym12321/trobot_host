use super::{Error, HEADER, Message, USB_LIMIT};
use std::ffi::{c_int, c_void};
use std::io;
use std::ptr::null_mut;

const FRAME: usize = HEADER + USB_LIMIT;

pub fn matches_id(vendor: u16, product: u16) -> bool {
    matches!((vendor, product), (0x0304, 0x2333) | (0x0483, 0x5741))
}

pub struct Rx {
    bytes: [u8; FRAME],
    used: usize,
    limit: usize,
    sizes: Vec<u16>,
}

impl Default for Rx {
    fn default() -> Self {
        Self { bytes: [0; FRAME], used: 0, limit: USB_LIMIT, sizes: Vec::new() }
    }
}

impl Rx {
    pub fn configure(&mut self, board: &super::discovery::Board) {
        self.limit = USB_LIMIT.min(board.max_payload as usize);
        self.sizes = board.tx.iter().map(|ch| ch.size).collect();
    }

    /// 尽早校验头，失步后调用方必须重新打开接口。一次只取一帧。
    pub fn next(&mut self, input: &mut &[u8]) -> Result<Option<Message<'_>>, Error> {
        if self.used < HEADER {
            self.fill(input, HEADER);
            if self.used < HEADER {
                return Ok(None);
            }
        }
        let (id, size) = Message::parse_header(*self.bytes.first_chunk().unwrap(), self.limit)?;
        if id != 0 && self.sizes.get(id as usize - 1).is_some_and(|&n| n as usize != size) {
            return Err(Error::Length);
        }
        let total = HEADER + size;
        self.fill(input, total);
        if self.used < total {
            return Ok(None);
        }
        self.used = 0;
        Ok(Some(Message { id, payload: &self.bytes[HEADER..total] }))
    }

    fn fill(&mut self, input: &mut &[u8], end: usize) {
        let n = input.len().min(end - self.used);
        let (bytes, rest) = input.split_at(n);
        self.bytes[self.used..self.used + n].copy_from_slice(bytes);
        self.used += n;
        *input = rest;
    }
}

// libusb-1.0 公共 ABI。配置及其各层数组均归 libusb 所有，释放配置前拷出端点号。
#[repr(C)]
struct Descriptor {
    length: u8, kind: u8, version: u16, class: u8, subclass: u8, protocol: u8, packet: u8,
    vendor: u16, product: u16, release: u16, manufacturer: u8, name: u8, serial: u8, configs: u8,
}

#[repr(C)]
struct Config {
    length: u8, kind: u8, total: u16, count: u8, number: u8, name: u8, attributes: u8, power: u8,
    interfaces: *const Interface, extra: *const u8, extra_len: c_int,
}

#[repr(C)]
struct Interface {
    settings: *const Setting,
    count: c_int,
}

#[repr(C)]
struct Setting {
    length: u8, kind: u8, number: u8, alternate: u8, count: u8,
    class: u8, subclass: u8, protocol: u8, name: u8,
    endpoints: *const Endpoint, extra: *const u8, extra_len: c_int,
}

#[repr(C)]
struct Endpoint {
    length: u8, kind: u8, address: u8, attributes: u8, packet: u16,
    interval: u8, refresh: u8, sync: u8, extra: *const u8, extra_len: c_int,
}

type Ptr = *mut c_void;

#[cfg_attr(target_os = "linux", link(name = "libusb-1.0.so.0", modifiers = "+verbatim"))]
#[cfg_attr(windows, link(name = "libusb-1.0", kind = "raw-dylib"))]
unsafe extern "system" {
    fn libusb_init(ctx: *mut Ptr) -> c_int;
    fn libusb_exit(ctx: Ptr);
    fn libusb_get_device_list(ctx: Ptr, list: *mut *mut Ptr) -> isize;
    fn libusb_free_device_list(list: *mut Ptr, unref: c_int);
    #[cfg(target_os = "linux")]
    fn libusb_get_bus_number(dev: Ptr) -> u8;
    #[cfg(target_os = "linux")]
    fn libusb_get_device_address(dev: Ptr) -> u8;
    fn libusb_get_device_descriptor(dev: Ptr, desc: *mut Descriptor) -> c_int;
    fn libusb_get_active_config_descriptor(dev: Ptr, config: *mut *mut Config) -> c_int;
    fn libusb_free_config_descriptor(config: *mut Config);
    fn libusb_open(dev: Ptr, handle: *mut Ptr) -> c_int;
    fn libusb_close(handle: Ptr);
    fn libusb_claim_interface(handle: Ptr, interface: c_int) -> c_int;
    fn libusb_release_interface(handle: Ptr, interface: c_int) -> c_int;
    fn libusb_control_transfer(handle: Ptr, kind: u8, request: u8, value: u16, index: u16,
                               data: *mut u8, len: u16, timeout: u32) -> c_int;
    fn libusb_clear_halt(handle: Ptr, endpoint: u8) -> c_int;
    fn libusb_bulk_transfer(handle: Ptr, endpoint: u8, data: *mut u8, len: c_int,
                            actual: *mut c_int, timeout: u32) -> c_int;
}

fn check(operation: &str, status: c_int) -> io::Result<()> {
    if status == 0 { Ok(()) } else { Err(io::Error::other(format!("libusb {operation}: {status}"))) }
}

struct Context(Ptr);
struct Devices(*mut Ptr);
struct Configuration(*mut Config);

impl Drop for Context {
    fn drop(&mut self) { unsafe { libusb_exit(self.0) } }
}

impl Drop for Devices {
    fn drop(&mut self) { unsafe { libusb_free_device_list(self.0, 1) } }
}

impl Drop for Configuration {
    fn drop(&mut self) { unsafe { libusb_free_config_descriptor(self.0) } }
}

struct Pipes {
    interface: u8,
    input: u8,
    output: u8,
}

impl Configuration {
    fn pipes(&self, target: Option<Address>) -> io::Result<Option<Pipes>> {
        let mut found = None;
        let config = unsafe { &*self.0 };
        for i in 0..config.count {
            let interface = unsafe { &*config.interfaces.add(i as usize) };
            for j in 0..interface.count {
                let alt = unsafe { &*interface.settings.add(j as usize) };
                if target.is_some_and(|addr| addr.interface != alt.number) {
                    continue;
                }
                if (alt.class, alt.subclass, alt.protocol, alt.alternate, alt.count) != (255, 0, 0, 0, 2) {
                    continue;
                }
                let endpoints = unsafe { std::slice::from_raw_parts(alt.endpoints, 2) };
                let bulk = |ep: &Endpoint| ep.attributes & 3 == 2 && (1..=15).contains(&(ep.address & 0x7f));
                if !endpoints.iter().all(bulk) {
                    continue;
                }
                let a = endpoints[0].address;
                let b = endpoints[1].address;
                if (a ^ b) & 0x80 == 0 {
                    continue;
                }
                if found.is_some() {
                    return Err(io::Error::other("multiple USB Bridge interfaces"));
                }
                let (input, output) = if a & 0x80 != 0 { (a, b) } else { (b, a) };
                found = Some(Pipes { interface: alt.number, input, output });
            }
        }
        Ok(found)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub bus: u8,
    pub device: u8,
    pub interface: u8,
}

pub struct Port {
    _context: Context,
    handle: Ptr,
    pipes: Pipes,
}

// libusb 允许同一设备并发同步传输。端点配置只读，收发各用独立缓冲区，
// 引用存活期间 Drop 无法释放接口或关闭上下文。
#[cfg(target_os = "linux")]
unsafe impl Sync for Port {}

impl Port {
    pub fn open() -> io::Result<Self> {
        Self::find(None)
    }

    #[cfg(target_os = "linux")]
    pub fn open_at(address: Address) -> io::Result<Self> {
        Self::find(Some(address))
    }

    fn find(target: Option<Address>) -> io::Result<Self> {
        let mut ctx = null_mut();
        check("init", unsafe { libusb_init(&mut ctx) })?;
        let context = Context(ctx);
        let mut list = null_mut();
        let count = unsafe { libusb_get_device_list(ctx, &mut list) };
        if count < 0 {
            return Err(io::Error::other(format!("libusb enumerate: {count}")));
        }
        let devices = Devices(list);
        let mut found = None;
        for i in 0..count {
            let dev = unsafe { *devices.0.add(i as usize) };
            #[cfg(target_os = "linux")]
            if let Some(addr) = target {
                let location = unsafe { (libusb_get_bus_number(dev), libusb_get_device_address(dev)) };
                if location != (addr.bus, addr.device) {
                    continue;
                }
            }
            let mut desc = std::mem::MaybeUninit::uninit();
            check("device descriptor", unsafe { libusb_get_device_descriptor(dev, desc.as_mut_ptr()) })?;
            let desc = unsafe { desc.assume_init() };
            if !matches_id(desc.vendor, desc.product) {
                continue;
            }
            let mut config = null_mut();
            check("active config", unsafe { libusb_get_active_config_descriptor(dev, &mut config) })?;
            if let Some(pipes) = Configuration(config).pipes(target)? {
                if found.is_some() {
                    return Err(io::Error::other("multiple USB Bridge devices"));
                }
                found = Some((dev, pipes));
            }
        }
        let (dev, pipes) = found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound,
            "no USB Bridge interface (0304:2333 or 0483:5741)"))?;
        let mut handle = null_mut();
        let status = unsafe { libusb_open(dev, &mut handle) };
        #[cfg(target_os = "linux")]
        if status == -3 {
            let bus = unsafe { libusb_get_bus_number(dev) };
            let addr = unsafe { libusb_get_device_address(dev) };
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!(
                "libusb open: {status} (access denied to /dev/bus/usb/{bus:03}/{addr:03}, run sudo ./udev/install.sh in trobot_host)"
            )));
        }
        check("open", status)?;
        drop(devices);
        let interface = pipes.interface;
        let claim = unsafe { libusb_claim_interface(handle, interface.into()) };
        if claim != 0 {
            unsafe { libusb_close(handle) };
            return Err(io::Error::other(format!("libusb claim interface {interface}: {claim}")));
        }
        let port = Self { _context: context, handle, pipes };
        check("reset stream", unsafe {
            libusb_control_transfer(handle, 0x41, 0x52, 0, interface.into(), null_mut(), 0, 1000)
        })?;
        check("clear OUT", unsafe { libusb_clear_halt(handle, port.pipes.output) })?;
        check("clear IN", unsafe { libusb_clear_halt(handle, port.pipes.input) })?;
        Ok(port)
    }

    pub fn send(&self, bytes: &[u8]) -> io::Result<()> {
        let mut actual = 0;
        // Bulk OUT 仅读取调用方的缓冲区，返回时传输已完成或取消。
        check("bulk OUT", unsafe {
            libusb_bulk_transfer(self.handle, self.pipes.output, bytes.as_ptr().cast_mut(),
                                 bytes.len().try_into().map_err(|_| io::ErrorKind::InvalidInput)?,
                                 &mut actual, 500)
        })?;
        if actual as usize != bytes.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short USB write"));
        }
        Ok(())
    }

    /// 超时也可能带回部分数据。空完成（包括 ZLP）只结束本次传输。
    pub fn receive(&self, buf: &mut [u8; 4096], timeout_ms: u32) -> io::Result<usize> {
        const TIMEOUT: c_int = -7;
        let mut actual = 0;
        let rc = unsafe {
            libusb_bulk_transfer(self.handle, self.pipes.input, buf.as_mut_ptr(), buf.len() as c_int,
                                 &mut actual, timeout_ms)
        };
        if rc != TIMEOUT {
            check("bulk IN", rc)?;
        }
        Ok(actual as usize)
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        unsafe {
            libusb_release_interface(self.handle, self.pipes.interface.into());
            libusb_close(self.handle);
        }
    }
}

#[test]
fn max_frame_split_before_coalesced_reply() {
    let mut bytes = vec![1, 0, 0xfc, 7];
    bytes.extend((0..2044).map(|i| i as u8));
    bytes.extend([0, 0, 6, 0, 0x84, 0, 4, 0, 1, 0]);
    for cut in 1..2048 {
        let mut rx = Rx::default();
        let (mut first, mut last) = bytes.split_at(cut);
        assert_eq!(rx.next(&mut first), Ok(None));
        assert!(first.is_empty());
        assert_eq!(rx.next(&mut &[][..]), Ok(None));
        assert_eq!(rx.next(&mut last), Ok(Some(Message { id: 1, payload: &bytes[4..2048] })));
        assert_eq!(rx.next(&mut last), Ok(Some(Message { id: 0, payload: &bytes[2052..] })));
        assert!(last.is_empty());
    }
}

#[test]
fn invalid_header_stops_before_following_bytes() {
    use crate::device::discovery::{Board, Channel};
    let board = Board {
        name: "chassis".into(), uid: [0; 12], max_payload: 128,
        tx: vec![Channel { id: 1, name: "drive".into(), size: 20 }], rx: Vec::new(),
    };
    for header in [[0, 0, 0, 0], [2, 0, 129, 0], [1, 0, 19, 0]] {
        let mut rx = Rx::default();
        rx.configure(&board);
        let mut input = &header[..];
        assert_eq!(rx.next(&mut input), Err(Error::Length));
    }
}
