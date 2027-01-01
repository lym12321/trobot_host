use std::env;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use trobot_protocol::device::{Baud, discovery::parse_uid, usb::{self, Address}};

const BRIDGE: &str = "trobot bridge";
pub const USAGE: &str = "usage: trobotd [--config FILE]
       trobotd [--usb] [PORT [--baud RATE] ...]

trobotd                       Watch for TRobot USB Bulk and CDC boards
trobotd --config FILE         Use FILE instead of ~/.config/trobot/devices.conf
trobotd --usb                 Use Bulk only, including older unnamed interfaces
trobotd /dev/ttyUSB0 --baud 2000000
                              Use the specified port (default 115200)

Explicit ports and --usb bypass the config file. Each config line contains
an absolute path, 115200 or 2000000, and an optional 24-digit hexadecimal UID.
Run trobot list in another terminal to see connected boards.";

pub struct Serial {
    path: String,
    pub baud: Baud,
    pub uid: Option<[u8; 12]>,
}

pub struct Config {
    pub serial: Vec<Serial>,
    auto: bool,
    pub bulk: bool,
}

impl Config {
    pub fn load() -> io::Result<Self> {
        let mut args = env::args().skip(1).peekable();
        let auto = args.peek().is_none_or(|s| s == "--config");
        let mut cfg = Self { serial: Vec::new(), auto, bulk: auto };
        if auto {
            let explicit = args.next().is_some();
            let path = if explicit {
                let file = args.next().ok_or_else(|| io::Error::other(USAGE))?;
                if args.next().is_some() {
                    return Err(io::Error::other(USAGE));
                }
                PathBuf::from(file)
            } else {
                let dir = |key| env::var_os(key).map(PathBuf::from).filter(|p| p.is_absolute());
                let Some(base) = dir("XDG_CONFIG_HOME").or_else(|| dir("HOME").map(|p| p.join(".config")))
                else { return Ok(cfg) };
                base.join("trobot/devices.conf")
            };
            match fs::read_to_string(&path) {
                Ok(text) => cfg.parse(&text),
                Err(e) if !explicit && e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }.map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
            return Ok(cfg);
        }

        while let Some(path) = args.next() {
            if path == "--usb" && !cfg.bulk {
                cfg.bulk = true;
                continue;
            }
            if path.is_empty() || path.starts_with('-') {
                return Err(io::Error::other(USAGE));
            }
            let baud = if args.peek().is_some_and(|s| s == "--baud") {
                args.next();
                let rate = args.next().ok_or_else(|| io::Error::other(USAGE))?;
                rate.parse().map_err(io::Error::other)?
            } else {
                Baud::default()
            };
            cfg.add(Serial { path, baud, uid: None })?;
        }
        Ok(cfg)
    }

    fn parse(&mut self, text: &str) -> io::Result<()> {
        for (i, line) in text.lines().enumerate() {
            let mut fields = line.split('#').next().unwrap().split_whitespace();
            let Some(path) = fields.next() else { continue };
            let invalid = || io::Error::other(format!("line {}: expected /dev/PORT 115200|2000000 [UID]", i + 1));
            if !Path::new(path).is_absolute() {
                return Err(invalid());
            }
            let baud = fields.next().and_then(|s| s.parse().ok()).ok_or_else(invalid)?;
            let uid = fields.next().map(|s| parse_uid(s).ok_or_else(invalid)).transpose()?;
            if fields.next().is_some() {
                return Err(invalid());
            }
            self.add(Serial { path: path.into(), baud, uid })?;
        }
        Ok(())
    }

    fn add(&mut self, port: Serial) -> io::Result<()> {
        if self.serial.iter().any(|s| s.path == port.path) {
            return Err(io::Error::other(format!("duplicate port: {}", port.path)));
        }
        self.serial.push(port);
        Ok(())
    }

    pub fn serial(&mut self, target: &Target) -> Option<&mut Serial> {
        let Target::Serial(path) = target else { return None };
        self.serial.iter_mut().find(|s| s.path == *path)
    }

    pub fn targets(&self, scan_usb: bool) -> Vec<Target> {
        let mut targets = Vec::new();
        let mut claimed = Vec::new();
        for port in &self.serial {
            if let Ok(meta) = fs::metadata(&port.path) {
                if !meta.file_type().is_char_device() || claimed.contains(&meta.rdev()) {
                    continue;
                }
                claimed.push(meta.rdev());
                targets.push(Target::Serial(port.path.clone()));
            }
        }
        if !scan_usb {
            return targets;
        }
        let Ok(entries) = fs::read_dir("/sys/bus/usb/devices") else { return targets };
        for entry in entries.flatten() {
            if !entry.file_name().as_encoded_bytes().contains(&b':') {
                continue;
            }
            let Ok(interface) = entry.path().canonicalize() else { continue };
            if !matches_board(&interface) {
                continue;
            }
            if self.auto && attribute(&interface, "interface").as_deref() != Some(BRIDGE) {
                continue;
            }
            let class = attribute(&interface, "bInterfaceClass");
            let sub = attribute(&interface, "bInterfaceSubClass");
            match (class.as_deref(), sub.as_deref()) {
                (Some("ff"), Some("00")) if attribute(&interface, "bInterfaceProtocol").as_deref() == Some("00") => {
                    if let Some(addr) = address(&interface) {
                        targets.push(Target::Bulk(addr));
                    }
                }
                (Some("02"), Some("02")) if self.auto => {
                    let Ok(ttys) = fs::read_dir(interface.join("tty")) else { continue };
                    for tty in ttys.flatten() {
                        if let Some(target) = cdc_target(tty, &claimed) {
                            targets.push(target);
                        }
                    }
                }
                _ => {}
            }
        }
        targets
    }
}

fn attribute(dir: &Path, key: &str) -> Option<String> {
    fs::read_to_string(dir.join(key)).ok().map(|s| s.trim().to_owned())
}

fn matches_board(interface: &Path) -> bool {
    let Some(board) = interface.parent() else { return false };
    let id = |key| u16::from_str_radix(&attribute(board, key)?, 16).ok();
    let (Some(vendor), Some(product)) = (id("idVendor"), id("idProduct")) else { return false };
    usb::matches_id(vendor, product)
}

fn address(interface: &Path) -> Option<Address> {
    let board = interface.parent()?;
    Some(Address {
        bus: attribute(board, "busnum")?.parse().ok()?,
        device: attribute(board, "devnum")?.parse().ok()?,
        interface: u8::from_str_radix(&attribute(interface, "bInterfaceNumber")?, 16).ok()?,
    })
}

#[derive(PartialEq, Eq)]
pub enum Target {
    Serial(String),
    Cdc { path: String, tty: PathBuf },
    Bulk(Address),
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bulk(a) => write!(f, "usb {}:{}:{}", a.bus, a.device, a.interface),
            Self::Serial(path) | Self::Cdc { path, .. } => f.write_str(path),
        }
    }
}

impl Target {
    pub fn transport(&self) -> &'static str {
        match self {
            Self::Serial(_) => "serial",
            Self::Cdc { .. } => "cdc",
            Self::Bulk(_) => "bulk",
        }
    }
}

fn cdc_target(entry: fs::DirEntry, claimed: &[u64]) -> Option<Target> {
    let name = entry.file_name();
    let number = name.to_str()?.strip_prefix("ttyACM")?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let path = format!("/dev/ttyACM{number}");
    let meta = fs::metadata(&path).ok()?;
    let tty = entry.path();
    if claimed.contains(&meta.rdev()) || !matches_cdc(&tty, &meta) {
        return None;
    }
    Some(Target::Cdc { path, tty })
}

fn matches_cdc(tty: &Path, meta: &fs::Metadata) -> bool {
    let Some(interface) = tty.parent().and_then(Path::parent) else { return false };
    // Linux dev_t 的低 8 位和第 20 位起为次设备号。拔插中 ttyACM 编号可能复用。
    let dev = meta.rdev();
    let number = format!("{}:{}", (dev >> 8) & 0xfff, (dev & 255) | (dev >> 12 & 0xfff00));
    meta.file_type().is_char_device() && attribute(tty, "dev").as_deref() == Some(&number)
        && matches_board(interface)
        && attribute(interface, "interface").as_deref() == Some(BRIDGE)
}

pub fn verify_cdc(tty: &Path, file: &File) -> io::Result<()> {
    if !matches_cdc(tty, &file.metadata()?) {
        return Err(io::Error::other("device changed during open"));
    }
    Ok(())
}

#[test]
fn configured_ports_require_an_explicit_rate_and_validate_the_full_uid() {
    let mut cfg = Config { serial: Vec::new(), auto: true, bulk: true };
    cfg.parse("# drive\n/dev/serial/by-id/drive 2000000 123456789ABCDEF013579BDF # left\n/dev/ttyS1 115200").unwrap();
    assert_eq!(cfg.serial.len(), 2);
    assert_eq!(cfg.serial[0].uid, Some([0x78, 0x56, 0x34, 0x12, 0xf0, 0xde, 0xbc, 0x9a, 0xdf, 0x9b, 0x57, 0x13]));
    assert_eq!(cfg.serial[1].uid, None);
    for bad in ["/dev/ttyS1 2000000", "/dev/a", "/dev/a 9600", "/dev/a 115200 12345678", "ttyS2 115200"] {
        assert!(cfg.parse(bad).is_err(), "{bad}");
    }
}
