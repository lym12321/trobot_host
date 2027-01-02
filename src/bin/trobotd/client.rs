use std::collections::VecDeque;
use std::io::{self, IoSlice, Read, Write};
use std::os::unix::net::UnixStream;
use trobot_protocol::device::discovery::{Board, Channel, Direction, FieldKey, RAW_ID};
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
    pub tx_queries: Vec<u8>,
    pub dead: bool,
    next_handle: u32,
    input: Vec<u8>,
    output: VecDeque<Packet>,
    restoring: Option<VecDeque<Packet>>,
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
            tx_queries: Vec::new(),
            dead: false,
            next_handle: 1,
            input: Vec::new(),
            output: VecDeque::new(),
            restoring: None,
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

    pub fn confirm(&mut self, role: Role, id: u16, status: u16) {
        let Some(i) = self.handles.iter().position(|h| h.role == role && h.id == id) else {
            return;
        };
        let h = &mut self.handles[i];
        let handle = h.number;
        let size = h.size;
        let request = std::mem::take(&mut h.waiting);
        if status != 0 && request == 0 {
            h.id = 0;
        } else if status != 0 {
            self.handles.swap_remove(i);
            let error = if role == Role::Writer { AcquireError(status) } else { SubscribeError(status) };
            self.reply(request, error);
        } else if request != 0 {
            let ack = if role == Role::Writer { Acquired { handle, size } } else { Subscribed { handle, size } };
            self.reply(request, ack);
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
        let latest = h.mode == Mode::Latest;
        let op = Data { generation, handle, host_mono_ns, data };
        let bytes = Frame { request: 0, op }.encode().unwrap();
        let output = self.restoring.as_mut().unwrap_or(&mut self.output);
        if latest {
            // 已经发出第一个字节的帧必须写完。
            if let Some(old) = output.iter_mut().rev().find(|p| p.handle == handle && p.sent == 0) {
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
        output.push_back(Packet { handle, recorded, bytes, sent: 0 });
    }

    pub fn discard(&mut self, handle: Option<u32>) {
        for queue in std::iter::once(&mut self.output).chain(&mut self.restoring) {
            queue.retain(|p| {
                // 录制的入队记录须先于失败与离线通知到达。
                if p.handle != 0 && p.sent == 0 && handle.map_or(!p.recorded, |n| n == p.handle) {
                    self.data_bytes -= p.bytes.len();
                    return false;
                }
                true
            });
        }
    }

    pub fn fail_tx_queries(&mut self, status: u16) {
        let queries = std::mem::take(&mut self.tx_queries);
        let mut input = queries.as_slice();
        while !input.is_empty() {
            let raw = input;
            Frame::decode(&mut input).expect("validated TX query").expect("complete TX query");
            let reply = Frame::error_reply(raw, status).unwrap();
            self.reply(reply.request, reply.op);
        }
    }

    pub fn offline(&mut self, generation: u32) {
        self.discard(None);
        self.fail_tx_queries(super::OFFLINE);
        let mut i = 0;
        while i < self.handles.len() {
            let h = &self.handles[i];
            if h.waiting != 0 {
                self.confirm(h.role, h.id, super::OFFLINE);
            } else if h.role == Role::Writer {
                self.handles.swap_remove(i);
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
        // 先确认的通道可能立即发样本。与正常输出共享预算，等 STATE 后再交付。
        self.restoring = Some(VecDeque::new());
        for h in &mut self.handles {
            if h.name.is_empty() {
                h.id = if board.raw_available() && h.size == board.max_payload { RAW_ID } else { 0 };
                continue;
            }
            let dir = if h.role == Role::Tx { Direction::Tx } else { Direction::Rx };
            // ID 从 1 开始。暂时标记未匹配项，恢复中断后可用原句柄再匹配。
            h.id = board.channel(dir, &h.name, h.size).map_or(0, |ch| ch.id);
            if h.record_after.is_some() {
                h.record_after = Some(0);
            }
        }
    }

    pub fn online(&mut self, generation: u32) {
        let mut i = 0;
        while i < self.handles.len() {
            if self.handles[i].id != 0 {
                i += 1;
            } else {
                let old = self.handles.swap_remove(i);
                self.reply(0, Invalidated(old.number));
            }
        }
        self.reply(0, State { generation, online: true });
        if let Some(mut samples) = self.restoring.take() {
            self.output.append(&mut samples);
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
            // 2048 B 最多完成 410 条 5 B USB 消息。Linux IOV_MAX 允许一次写 1024 段。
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

#[test]
fn interrupted_restore_preserves_handles_and_discards_staged_samples() {
    let (socket, _peer) = UnixStream::pair().unwrap();
    let mut client = Client::new(socket);
    let mut board = Board {
        name: "board".into(), uid: [0; 12], max_payload: 480, rx: vec![],
        tx: vec![
            Channel { id: 1, name: "speed".into(), size: 1 },
            Channel { id: 2, name: "temp".into(), size: 1 },
        ],
    };
    let speed = client.register(Role::Tx, &board.tx[0], Mode::Latest, 0);
    let temp = client.register(Role::Tx, &board.tx[1], Mode::Queue, 0);
    board.tx[1].size = 2;
    client.rebind(&board);
    client.deliver(Role::Tx, 1, 2, 10, &[1]);
    assert!(!client.writing());
    client.discard(None);
    assert_eq!(client.data_bytes, 0);

    board.tx[1].size = 1;
    client.rebind(&board);
    assert_eq!(client.find(Role::Tx, 2).unwrap().number, temp);
    client.deliver(Role::Tx, 1, 2, 20, &[2]);
    client.deliver(Role::Tx, 1, 2, 30, &[3]);
    assert_eq!(client.latest_overwrite, 1);
    client.online(2);
    assert_eq!(client.output.len(), 2);
    assert_eq!(client.output[1].handle, speed);
    let sample = Frame::decode(&mut client.output[1].bytes.as_slice()).unwrap().unwrap();
    assert!(matches!(sample.op, Data { host_mono_ns: 30, data: [3], .. }));
}
