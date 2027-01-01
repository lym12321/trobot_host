use std::collections::VecDeque;
use std::io::{self, IoSlice, Read, Write};
use std::os::unix::net::UnixStream;
use trobot_protocol::device::discovery::{Board, Channel, Direction, FieldKey};
use trobot_protocol::ipc::{self, Frame, Mode, Operation};
use Operation::*;

// 回复单独保留一条最大 IPC 帧的空间。
const DATA_BUDGET: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Tx,
    Observer,
    Writer,
}

pub struct Handle {
    pub number: u32,
    pub role: Role,
    pub id: u16,
    pub size: u16,
    pub name: String,
    pub mode: Mode,
    pub waiting: u32,
    pub record_after: Option<u64>,
}

struct Packet {
    handle: u32, // 0 表示回复或状态
    recorded: bool,
    bytes: Vec<u8>,
    sent: usize,
}

pub struct Client {
    pub socket: UnixStream,
    pub handles: Vec<Handle>,
    pub stats_request: u32,
    pub stats_after: u64,
    pub schema_request: Option<(u32, FieldKey)>,
    pub dead: bool,
    next_handle: u32,
    input: Vec<u8>,
    output: VecDeque<Packet>,
    control_bytes: usize,
    data_bytes: usize,
    queue_drop: u64,
    latest_overwrite: u64,
    pub write_failed: u64,
}

impl Client {
    pub fn new(socket: UnixStream) -> Self {
        Self {
            socket,
            handles: Vec::new(),
            stats_request: 0,
            stats_after: 0,
            schema_request: None,
            dead: false,
            next_handle: 1,
            input: Vec::new(),
            output: VecDeque::new(),
            control_bytes: 0,
            data_bytes: 0,
            queue_drop: 0,
            latest_overwrite: 0,
            write_failed: 0,
        }
    }

    pub fn find(&self, role: Role, id: u16) -> Option<&Handle> {
        self.handles.iter().find(|h| h.role == role && h.id == id)
    }

    pub fn register(&mut self, role: Role, ch: &Channel, mode: Mode, waiting: u32) -> u32 {
        let number = self.next_handle;
        self.next_handle += 1;
        self.handles.push(Handle {
            number, role, id: ch.id, name: ch.name.clone(), size: ch.size, mode, waiting,
            record_after: None,
        });
        number
    }

    pub fn confirm(&mut self, ch: &Channel, status: u16) {
        let Some(i) = self.handles.iter().position(|h| h.role == Role::Tx && h.id == ch.id) else {
            return;
        };
        let h = &mut self.handles[i];
        let handle = h.number;
        let request = std::mem::take(&mut h.waiting);
        if status != 0 {
            self.handles.swap_remove(i);
            let op = if request == 0 { Invalidated(handle) } else { SubscribeError(status) };
            self.reply(request, op);
        } else if request != 0 {
            self.reply(request, Subscribed { handle, size: ch.size });
        }
    }

    pub fn reply(&mut self, request: u32, op: Operation<'_>) {
        let bytes = Frame { request, op }.encode().unwrap();
        self.control_bytes += bytes.len();
        if self.control_bytes > ipc::MAX_FRAME {
            self.dead = true;
            return;
        }
        self.output.push_back(Packet { handle: 0, recorded: false, bytes, sent: 0 });
    }

    pub fn stats_ready(&self, through: u64) -> bool {
        self.stats_request != 0 && self.stats_after <= through
    }

    pub fn stats(&mut self, device: &[u8; 32], through: u64) {
        if self.stats_ready(through) {
            let request = std::mem::take(&mut self.stats_request);
            self.reply(request, Counters {
                device,
                queue_drop: self.queue_drop,
                latest_overwrite: self.latest_overwrite,
                write_failed: self.write_failed,
            });
        }
    }

    pub fn deliver(&mut self, role: Role, id: u16, generation: u32, host_mono_ns: u64, data: &[u8]) {
        let Some(h) = self.find(role, id) else { return };
        if h.waiting != 0 {
            return;
        }
        let handle = h.number;
        let recorded = h.record_after.is_some();
        let op = Data { generation, handle, host_mono_ns, data };
        let bytes = Frame { request: 0, op }.encode().unwrap();
        if h.mode == Mode::Latest {
            // 已经发出第一个字节的帧必须写完。
            if let Some(old) = self.output.iter_mut().rev().find(|p| p.handle == handle && p.sent == 0) {
                old.bytes = bytes;
                self.latest_overwrite += 1;
                return;
            }
        }
        if self.data_bytes + bytes.len() > DATA_BUDGET {
            self.queue_drop += 1;
            return;
        }
        self.data_bytes += bytes.len();
        self.output.push_back(Packet { handle, recorded, bytes, sent: 0 });
    }

    pub fn discard(&mut self, handle: Option<u32>) {
        self.output.retain(|p| {
            // 录制的入队记录须先于失败与离线通知到达。
            if p.handle != 0 && p.sent == 0 && handle.map_or(!p.recorded, |n| n == p.handle) {
                self.data_bytes -= p.bytes.len();
                return false;
            }
            true
        });
    }

    pub fn offline(&mut self, generation: u32) {
        self.discard(None);
        self.handles.retain(|h| h.role != Role::Writer);
        let mut i = 0;
        while i < self.handles.len() {
            let request = self.handles[i].waiting;
            if request != 0 {
                self.handles.swap_remove(i);
                self.reply(request, SubscribeError(super::OFFLINE));
            } else {
                i += 1;
            }
        }
        if self.stats_request != 0 {
            let request = std::mem::take(&mut self.stats_request);
            self.reply(request, StatsError(super::OFFLINE));
        }
        if let Some((request, _)) = self.schema_request.take() {
            self.reply(request, SchemaError(super::OFFLINE));
        }
        self.reply(0, State { generation, online: false });
    }

    pub fn rebind(&mut self, board: &Board) {
        let mut i = 0;
        while i < self.handles.len() {
            let h = &mut self.handles[i];
            let dir = if h.role == Role::Tx { Direction::Tx } else { Direction::Rx };
            if let Some(ch) = board.channel(dir, &h.name, h.size) {
                h.id = ch.id;
                if h.record_after.is_some() {
                    h.record_after = Some(0);
                }
                i += 1;
            } else {
                let old = self.handles.swap_remove(i);
                self.reply(0, Invalidated(old.number));
            }
        }
    }

    pub fn writing(&self) -> bool {
        !self.output.is_empty()
    }

    pub fn flush(&mut self) -> io::Result<()> {
        // 一次设备读取可带来多帧。每轮只做一次非阻塞写，避免积压或独占主循环。
        let Some(front) = self.output.front() else { return Ok(()) };
        let result = if self.output.len() == 1 {
            self.socket.write(&front.bytes[front.sent..])
        } else {
            // 4096 B 最多完成 820 条 5 B USB 消息。Linux IOV_MAX 允许一次写 1024 段。
            let mut batch = [IoSlice::new(&[]); 1024];
            let n = self.output.len().min(batch.len());
            for (slice, p) in batch.iter_mut().zip(&self.output) {
                *slice = IoSlice::new(&p.bytes[p.sent..]);
            }
            self.socket.write_vectored(&batch[..n])
        };
        let mut written = match result {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        };
        while written != 0 {
            let p = self.output.front_mut().unwrap();
            let remaining = p.bytes.len() - p.sent;
            if written < remaining {
                p.sent += written;
                break;
            }
            written -= remaining;
            if p.handle == 0 {
                self.control_bytes -= p.bytes.len();
            } else {
                self.data_bytes -= p.bytes.len();
            }
            self.output.pop_front();
        }
        Ok(())
    }

    /// 交给调用者处理一批请求，残帧下轮再拼。
    pub fn read(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = [0; 4096];
        match self.socket.read(&mut bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => self.input.extend_from_slice(&bytes[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        Ok(std::mem::take(&mut self.input))
    }

    pub fn keep(&mut self, mut bytes: Vec<u8>, consumed: usize) {
        bytes.drain(..consumed);
        self.input = bytes;
    }
}
