"""Linux trobotd 客户端。按板端字段名收发，也可指定小端 Struct 或字节数。"""
import ctypes as c
from contextlib import ExitStack
from math import ceil, isfinite
from os import getpid
from pathlib import Path
from struct import Struct, error as StructError
from threading import RLock
from time import monotonic
from types import SimpleNamespace
from typing import NamedTuple, Union
from weakref import WeakSet, finalize

TX, RX = 0, 1
QUEUE, LATEST = 0, 1
WENT_OFFLINE, ONLINE, WRITE_FAILED = 0, 1, 2
OFFLINE, STALE = 5, 7
DISCONNECTED = -3
_AGAIN = -1


class Sample(NamedTuple):
    data: Union[bytes, tuple, SimpleNamespace]
    generation: int
    host_mono_ns: int
    skipped: int


class Device(NamedTuple):
    name: str
    uid: str
    online: bool
    transport: str


class Channel(NamedTuple):
    name: str
    direction: str
    size: int


class Stats(c.Structure):
    _fields_ = [(name, c.c_uint32) for name in (
        "tx_accepted", "tx_bytes", "tx_rejected", "tx_overwritten",
        "rx_accepted", "rx_bytes", "rx_invalid", "sessions",
    )] + [(name, c.c_uint64) for name in ("queue_drop", "latest_overwrite", "write_failed")]

    def __repr__(self):
        values = ", ".join(f"{name}={getattr(self, name)}" for name, _ in self._fields_)
        return f"Stats({values})"


class _Info(c.Structure):
    _fields_ = [("generation", c.c_uint32), ("host_mono_ns", c.c_uint64), ("skipped", c.c_uint64)]


class Event(c.Structure):
    _fields_ = [(name, c.c_uint32) for name in ("kind", "generation", "request", "handle")]


if "__path__" in globals():
    _lib = c.CDLL(str(Path(__file__).with_name("libtrobot.so")))
else:
    _lib = c.CDLL("libtrobot.so")
_handle = c.c_void_p
_out = c.POINTER(_handle)
_device_fn = c.CFUNCTYPE(None, c.c_void_p, c.c_char_p, c.c_char_p, c.c_int, c.c_char_p)
_channel_fn = c.CFUNCTYPE(None, c.c_void_p, c.c_int, c.c_char_p, c.c_uint16)
_field_fn = c.CFUNCTYPE(None, c.c_void_p, c.c_char_p, c.c_int, c.c_uint16, c.c_uint16)
_lib.trobot_error_string.argtypes = [c.c_int]
_lib.trobot_error_string.restype = c.c_char_p
_lib.trobot_devices.argtypes = [_device_fn, c.c_void_p]
_lib.trobot_open_single.argtypes = [_out]
_lib.trobot_open.argtypes = [c.c_char_p, _out]
_lib.trobot_open_uid.argtypes = [c.c_char_p, _out]
_lib.trobot_generation.argtypes = [_handle, c.POINTER(c.c_uint32)]
_lib.trobot_channels.argtypes = [_handle, _channel_fn, c.c_void_p]
_lib.trobot_schema.argtypes = [
    _handle, c.c_int, c.c_char_p, _field_fn, c.c_void_p, c.POINTER(c.c_uint16), c.POINTER(c.c_uint32),
]
_lib.trobot_get_stats.argtypes = [_handle, c.POINTER(Stats)]
_lib.trobot_poll_event.argtypes = [_handle, c.POINTER(Event)]
_lib.trobot_receiver_open.argtypes = [_handle, c.c_int, c.c_char_p, c.c_size_t, c.c_int, _out]
_lib.trobot_sample.argtypes = [_handle, c.c_void_p, c.c_size_t, c.POINTER(_Info), c.c_int]
_sample_for = getattr(_lib, "trobot_sample_for", None)
if _sample_for is not None:
    _sample_for.argtypes = [*_lib.trobot_sample.argtypes[:-1], c.c_uint32]
_lib.trobot_sender_open.argtypes = [_handle, c.c_char_p, c.c_size_t, _out]
_lib.trobot_send.argtypes = [_handle, c.c_char_p, c.c_size_t, c.POINTER(c.c_uint32)]
_lib.trobot_send_once.argtypes = [
    _handle, c.c_char_p, c.c_uint32, c.c_char_p, c.c_size_t, c.POINTER(c.c_uint32),
]
_lib.trobot_board_close.argtypes = [_handle]
_lib.trobot_receiver_close.argtypes = [_handle]
_lib.trobot_sender_close.argtypes = [_handle]


class Error(RuntimeError):
    def __init__(self, code):
        self.code = code
        super().__init__(f"{_lib.trobot_error_string(code).decode()} ({code})")


def _check(status):
    if status:
        raise Error(status)


def _text(name):
    if "\0" in name:
        raise ValueError("embedded NUL")
    return name.encode("ascii")


def devices():
    result = []

    @_device_fn
    def visit(ctx, name, uid, online, transport):
        result.append(Device(name.decode(), uid.decode(), bool(online), transport.decode()))

    _check(_lib.trobot_devices(visit, None))
    return result


class _Schema:
    def __init__(self, board, direction, name):
        fields = []

        @_field_fn
        def visit(ctx, field, kind, offset, count):
            fields.append((field, kind, offset, count))

        size, generation = c.c_uint16(), c.c_uint32()
        _check(board._call(_lib.trobot_schema, direction, _text(name), visit, None,
                           c.byref(size), c.byref(generation)))
        self.size = size.value
        self.generation = generation.value
        self.fields = {}
        for field, kind, offset, count in fields:
            code = ("B", "b", "H", "h", "I", "i", "Q", "q", "f", "d")[kind - 1]
            self.fields[field.decode()] = (Struct(f"<{count}{code}"), offset, count)
        self.complete = sum(layout.size for layout, _, _ in self.fields.values()) == self.size

    def decode(self, data):
        if not self.fields:
            return data.raw
        values = {}
        for name, (layout, offset, count) in self.fields.items():
            value = layout.unpack_from(data, offset)
            values[name] = value[0] if count == 1 else value
        return SimpleNamespace(**values)

    def encode(self, args, fields):
        if args:
            if len(args) != 1 or fields:
                raise TypeError("pass one byte buffer or named fields")
            data = args[0] if isinstance(args[0], bytes) else memoryview(args[0]).tobytes()
            if len(data) != self.size:
                raise ValueError(f"expected {self.size} bytes, got {len(data)}")
            return data
        if not self.complete:
            raise ValueError("missing or incomplete schema, pass the entire payload as bytes")
        if fields.keys() != self.fields.keys():
            raise ValueError(f"expected fields {', '.join(self.fields)}, got {', '.join(fields)}")
        data = bytearray(self.size)
        for name, (layout, offset, count) in self.fields.items():
            value = fields[name]
            try:
                items = (value,) if count == 1 else tuple(value)
                if layout.format[-1] in "fd" and not all(map(isfinite, items)):
                    raise ValueError("expected finite numbers")
                layout.pack_into(data, offset, *items)
            except (TypeError, ValueError, OverflowError, StructError) as error:
                raise ValueError(f"{name}: {error}") from error
        return bytes(data)


def _layout(size):
    layout = size if isinstance(size, Struct) else None
    if layout is not None:
        if not layout.format.startswith("<"):
            raise ValueError("expected a little-endian struct format starting with '<'")
        size = layout.size
    if not isinstance(size, int) or not 1 <= size <= 65535:
        raise ValueError("expected a positive 16-bit channel size")
    return size, layout


def _close(pid, close, ptr):
    # fork 后子进程继承指针和 socket，但没有 SDK 收发线程。
    if pid == getpid():
        return close(ptr)


class _Handle:
    def __init__(self, ptr, close):
        self._ptr = ptr
        self._pid = getpid()
        self._release = finalize(self, _close, self._pid, close, ptr)
        # 退出时其他线程仍可能阻塞在 ctypes 中，让系统回收连接。
        self._release.atexit = False
        self._lock = RLock()

    def _guard(self):
        if self._pid != getpid():
            raise ValueError("inherited handle, open a new board in this process")
        return self._lock

    def _call(self, fn, *args):
        # ctypes 调用会释放 GIL，同一指针的使用与释放必须互斥。
        with self._guard():
            if not self._release.alive:
                raise ValueError("closed handle")
            return fn(self._ptr, *args)

    def close(self):
        if self._pid != getpid():
            return
        with self._lock:
            _check(self._release())

    def __enter__(self):
        return self

    def __exit__(self, kind, exc, tb):
        try:
            self.close()
        except Error as error:
            if exc is None:
                raise
            if hasattr(exc, "add_note"):
                exc.add_note(str(error))


class Receiver(_Handle):
    def __init__(self, ptr, size, layout, *, board=None, direction=None, name=None):
        super().__init__(ptr, _lib.trobot_receiver_close)
        self._size = size
        self._layout = layout
        self._board = board
        self._direction = direction
        self._name = name
        self._closing = False

    def close(self):
        self._closing = True
        super().close()

    def sample(self, *, wait=True, timeout=None):
        """timeout 以秒计，超时返回 None。默认等到有新样本或通道关闭。"""
        if wait not in (False, True):
            raise ValueError("wait must be a boolean")
        if timeout is not None:
            if not isfinite(timeout) or timeout < 0:
                raise ValueError("timeout must be finite and non-negative")
            if not wait and timeout:
                raise ValueError("cannot specify a positive timeout with wait=False")
            if timeout and _sample_for is None:
                raise RuntimeError("timed reads require an updated libtrobot.so")
            if timeout == 0:
                wait = False
        data = c.create_string_buffer(self._size)
        info = _Info()
        if not wait or _sample_for is None:
            status = self._call(_lib.trobot_sample, data, self._size, c.byref(info), int(wait))
            if status == _AGAIN:
                return None
        else:
            # 在原生层等数据，空闲时定期让 Python 处理 Ctrl+C 和其他线程的 close。
            deadline = None if timeout is None else monotonic() + timeout
            while not self._closing:
                ms = 200
                if deadline is not None:
                    remaining = min(ms / 1000, deadline - monotonic())
                    ms = max(0, ceil(remaining * 1000))
                status = self._call(_sample_for, data, self._size, c.byref(info), ms)
                if status != _AGAIN:
                    break
                if deadline is not None and monotonic() >= deadline:
                    return None
            else:
                raise ValueError("closed handle")
        _check(status)
        layout = self._layout
        if self._board is not None:
            if info.generation != layout.generation:
                layout = self._board._schema(self._direction, self._name)
                if info.generation != layout.generation or self._size != layout.size:
                    raise Error(STALE)
                self._layout = layout
            payload = layout.decode(data)
        else:
            payload = data.raw if layout is None else layout.unpack(data)
        return Sample(payload, info.generation, info.host_mono_ns, info.skipped)

    def recv(self, *, wait=True, timeout=None):
        frame = self.sample(wait=wait, timeout=timeout)
        return None if frame is None else frame.data


class Sender(_Handle):
    def __init__(self, ptr, layout):
        super().__init__(ptr, _lib.trobot_sender_close)
        self._layout = layout

    def send(self, /, *args, **fields):
        """返回 trobotd 入队请求号。关闭最后一个 Writer 会撤销尚未提交的指令。"""
        if isinstance(self._layout, _Schema):
            return self._send(self._layout.encode(args, fields))
        return self._send(*args, **fields)

    def _send(self, data):
        if isinstance(self._layout, Struct):
            data = self._layout.pack(*data)
        elif not isinstance(data, bytes):
            data = memoryview(data).tobytes()
        request = c.c_uint32()
        _check(self._call(_lib.trobot_send, data, len(data), c.byref(request)))
        return request.value


class Board(_Handle):
    def __init__(self, name=None, *, uid=None):
        if name is not None and uid is not None:
            raise ValueError("specify only one of name and uid")
        ptr = _handle()
        if uid is not None:
            _check(_lib.trobot_open_uid(_text(uid), c.byref(ptr)))
        elif name is not None:
            _check(_lib.trobot_open(_text(name), c.byref(ptr)))
        else:
            _check(_lib.trobot_open_single(c.byref(ptr)))
        super().__init__(ptr, _lib.trobot_board_close)
        self._schemas = {}
        self._channels = WeakSet()

    def close(self):
        if self._pid != getpid():
            return
        with self._lock, ExitStack() as stack:
            stack.callback(super().close)
            for channel in list(self._channels):
                stack.callback(channel.close)

    def channels(self):
        result = []

        @_channel_fn
        def visit(ctx, direction, name, size):
            result.append(Channel(name.decode(), "tx" if direction == TX else "rx", size))

        _check(self._call(_lib.trobot_channels, visit, None))
        return result

    def stats(self):
        stats = Stats()
        _check(self._call(_lib.trobot_get_stats, c.byref(stats)))
        return stats

    def _generation(self):
        generation = c.c_uint32()
        _check(self._call(_lib.trobot_generation, c.byref(generation)))
        return generation.value

    @property
    def status(self):
        """本地连接状态，online、offline 或 disconnected。"""
        generation = c.c_uint32()
        code = self._call(_lib.trobot_generation, c.byref(generation))
        if code == DISCONNECTED:
            return "disconnected"
        if code == OFFLINE:
            return "offline"
        _check(code)
        return "online"

    def _schema(self, direction, name):
        with self._guard():
            generation = self._generation()
            schema = self._schemas.get((direction, name))
            if schema is None or schema.generation != generation:
                schema = _Schema(self, direction, name)
                self._schemas[direction, name] = schema
            return schema

    def subscribe(self, name, *, latest=False):
        """订阅板端发布的数据，latest=True 时只保留最新一帧。"""
        return self.receiver(TX, name, mode=LATEST if latest else QUEUE)

    def observe(self, name, *, latest=False):
        """观察已经在 trobotd 入队的指令。"""
        return self.receiver(RX, name, mode=LATEST if latest else QUEUE)

    def recv(self, name, *, timeout=None):
        """订阅并接收一帧。持续读取请使用 subscribe。"""
        with self.subscribe(name) as reader:
            return reader.recv(timeout=timeout)

    def send(self, name, /, *args, **fields):
        """发送一次，等指令离开 trobotd 的设备队列后返回请求号。"""
        schema = self._schema(RX, name)
        data = schema.encode(args, fields)
        request = c.c_uint32()
        _check(self._call(_lib.trobot_send_once, _text(name), schema.generation, data, len(data), c.byref(request)))
        return request.value

    def receiver(self, direction=TX, name=None, size=None, mode=QUEUE):
        """只传通道名时订阅 TX。省略 size 时按板端字段表解码，无字段表则返回 bytes。"""
        if isinstance(direction, str) and name is None:
            name, direction = direction, TX
        if name is None:
            raise TypeError("missing channel name")
        if direction not in (TX, RX) or mode not in (QUEUE, LATEST):
            raise ValueError("invalid direction or mode")
        with self._guard():
            if size is None:
                layout = self._schema(direction, name)
                size = layout.size
            else:
                size, layout = _layout(size)
            ptr = _handle()
            _check(self._call(_lib.trobot_receiver_open, direction, _text(name), size, mode, c.byref(ptr)))
            if isinstance(layout, _Schema):
                reader = Receiver(ptr, size, layout, board=self, direction=direction, name=name)
                self._channels.add(reader)
                return reader
            return Receiver(ptr, size, layout)

    def sender(self, name, size=None):
        with self._guard():
            if size is None:
                layout = self._schema(RX, name)
                size = layout.size
            else:
                size, layout = _layout(size)
            ptr = _handle()
            _check(self._call(_lib.trobot_sender_open, _text(name), size, c.byref(ptr)))
            writer = Sender(ptr, layout)
            if isinstance(layout, _Schema):
                if self._generation() != layout.generation:
                    writer.close()
                    raise Error(STALE)
                self._channels.add(writer)
            return writer

    def poll_event(self):
        event = Event()
        status = self._call(_lib.trobot_poll_event, c.byref(event))
        if status == _AGAIN:
            return None
        _check(status)
        return event
