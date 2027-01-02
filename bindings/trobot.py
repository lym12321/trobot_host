"""Linux trobotd 客户端。按板端字段名收发，也可指定小端 Struct 或字节数。"""
import ctypes as c
from contextlib import ExitStack
from math import ceil, isfinite
from os import getpid
from pathlib import Path
from struct import Struct, error as StructError
from threading import Condition, Lock, RLock
from time import monotonic, sleep
from types import SimpleNamespace
from typing import NamedTuple, Union
from weakref import WeakSet, finalize

TX, RX = 0, 1
WENT_OFFLINE, ONLINE, WRITE_FAILED = 0, 1, 2
NOT_FOUND, BUSY, OFFLINE, SIZE, STALE = 2, 4, 5, 6, 7
INVALIDATED, DISCONNECTED = -2, -3
RAW_UNSUPPORTED, NO_RECEIVER = -6, -7
_MAX_PAYLOAD = 2044
_AGAIN = -1

# 顺序与 trobot.h 中从 1 开始的字段类型一致。
_FIELD_TYPES = {
    "B": "u8", "b": "i8", "H": "u16", "h": "i16", "I": "u32", "i": "i32",
    "Q": "u64", "q": "i64", "f": "f32", "d": "f64",
}
_FIELD_CODES = tuple(_FIELD_TYPES)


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
_lib.trobot_wait_ready.argtypes = [_handle, c.c_uint32, c.POINTER(c.c_size_t)]
if hasattr(_lib, "trobot_read"):
    _lib.trobot_read.argtypes = [_handle, c.c_void_p, c.c_size_t, c.POINTER(c.c_size_t), c.c_uint32]
    _lib.trobot_write.argtypes = [_handle, c.c_char_p, c.c_size_t, c.POINTER(c.c_uint32)]
_lib.trobot_subscription_open.argtypes = [
    _handle, c.c_int, c.c_char_p, c.c_size_t, c.c_size_t, c.POINTER(c.c_size_t), _out,
]
_lib.trobot_sample_for.argtypes = [_handle, c.c_void_p, c.c_size_t, c.POINTER(_Info), c.c_uint32]
_lib.trobot_publisher_open.argtypes = [_handle, c.c_char_p, c.c_size_t, _out]
_lib.trobot_publish.argtypes = [_handle, c.c_uint32, c.c_char_p, c.c_size_t, c.POINTER(c.c_uint32)]
_lib.trobot_send_once.argtypes = [
    _handle, c.c_char_p, c.c_uint32, c.c_char_p, c.c_size_t, c.POINTER(c.c_uint32),
]
_lib.trobot_board_close.argtypes = [_handle]
_lib.trobot_subscription_close.argtypes = [_handle]
_lib.trobot_publisher_close.argtypes = [_handle]


class Error(RuntimeError):
    def __init__(self, code, message=None):
        self.code = code
        message = message or _lib.trobot_error_string(code).decode()
        super().__init__(f"{message} ({code})")


def _check(status):
    if status:
        raise Error(status)


def _text(name):
    if "\0" in name:
        raise ValueError("embedded NUL")
    return name.encode("ascii")


def _direction(direction):
    if direction in ("tx", TX):
        return TX
    if direction in ("rx", RX):
        return RX
    raise ValueError("expected direction='tx' or 'rx'")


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
        status = board._call(_lib.trobot_schema, direction, _text(name), visit, None,
                             c.byref(size), c.byref(generation))
        board._check_channel(status, direction, name)
        self.size = size.value
        self.generation = generation.value
        self.fields = {}
        for field, kind, offset, count in fields:
            code = _FIELD_CODES[kind - 1]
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


def _deadline(timeout):
    if timeout is None:
        return None
    if not isfinite(timeout) or timeout < 0:
        raise ValueError("timeout must be finite and non-negative")
    return monotonic() + timeout


def _wait_ms(deadline):
    # 定期返回 Python 处理 Ctrl+C 或其他线程的 close。
    if deadline is None:
        return 200
    return max(0, ceil(min(0.2, deadline - monotonic()) * 1000))


class Subscription(_Handle):
    def __init__(self, board, direction, name, size, layout, callback, depth):
        if type(depth) is not int or not 1 <= depth <= c.c_size_t(-1).value:
            raise ValueError("depth must be a positive integer")
        if callback is not None and not callable(callback):
            raise TypeError("expected a callback")
        ptr, watch = _handle(), c.c_size_t()
        status = board._call(_lib.trobot_subscription_open, direction, _text(name), size, depth,
                             c.byref(watch) if callback is not None else None, c.byref(ptr))
        board._check_channel(status, direction, name, size)
        super().__init__(ptr, _lib.trobot_subscription_close)
        self._board = board
        self._direction = direction
        self._name = name
        self._size = size
        self._layout = layout
        self._callback = callback
        self._watch = watch.value
        self._closing = False
        if callback is not None:
            board._callbacks[self._watch] = self

    def close(self):
        if self._pid != getpid():
            return
        with self._board._lock:
            self._closing = True
            self._board._callbacks.pop(self._watch, None)
            if self._board._readers.get(self._name) is self:
                del self._board._readers[self._name]
            self._callback = None
            super().close()

    def sample(self, *, timeout=None):
        """返回含时间戳和丢帧数的样本，超时返回 None。"""
        deadline = _deadline(timeout)
        data = c.create_string_buffer(self._size)
        info = _Info()
        while not self._closing:
            status = self._call(_lib.trobot_sample_for, data, self._size, c.byref(info),
                                _wait_ms(deadline))
            if status == _AGAIN:
                if deadline is not None and monotonic() >= deadline:
                    return None
                continue
            if status == INVALIDATED:
                self.close()
            _check(status)
            layout = self._layout
            if isinstance(layout, _Schema):
                if info.generation != layout.generation:
                    try:
                        layout = self._board._schema(self._direction, self._name)
                    except Error as error:
                        if error.code not in (DISCONNECTED, OFFLINE, STALE):
                            raise
                        layout = None
                    if layout is None or info.generation != layout.generation:
                        if deadline is not None and monotonic() >= deadline:
                            return None
                        continue
                    if self._size != layout.size:
                        raise Error(STALE)
                    self._layout = layout
                payload = layout.decode(data)
            else:
                payload = data.raw if layout is None else layout.unpack(data)
            return Sample(payload, info.generation, info.host_mono_ns, info.skipped)
        raise ValueError("closed subscription")

    def recv(self, *, timeout=None):
        frame = self.sample(timeout=timeout)
        return None if frame is None else frame.data

    def __iter__(self):
        return self

    def __next__(self):
        if self._closing:
            raise StopIteration
        return self.recv()


class Publisher(_Handle):
    def __init__(self, board, name, size, layout):
        ptr = _handle()
        status = board._call(_lib.trobot_publisher_open, _text(name), size, c.byref(ptr))
        board._check_channel(status, RX, name, size)
        super().__init__(ptr, _lib.trobot_publisher_close)
        self._board = board
        self._name = name
        self._layout = layout
        self._size = size

    def publish(self, /, *args, **fields):
        """提交新指令并返回入队请求号，重连后按需重新申请写权限。"""
        layout = self._layout
        if isinstance(layout, _Schema):
            layout = self._board._schema(RX, self._name)
            if layout.size != self._size:
                raise Error(STALE)
            generation = layout.generation
            data = layout.encode(args, fields)
        else:
            generation = self._board._generation()
            if isinstance(layout, Struct):
                data = layout.pack(*args, **fields)
            elif len(args) == 1 and not fields:
                data = args[0] if isinstance(args[0], bytes) else memoryview(args[0]).tobytes()
            else:
                raise TypeError("expected one byte buffer")
        request = c.c_uint32()
        status = self._call(_lib.trobot_publish, generation, data, len(data), c.byref(request))
        self._board._check_channel(status, RX, self._name, len(data))
        return request.value


def _wait_open(name, uid, timeout, ptr):
    deadline = _deadline(timeout)
    target = _text(name) if name is not None else None
    hex24 = _text(uid) if uid is not None else None
    attempt = _lib.trobot_open_for
    attempt.argtypes = [c.c_char_p, c.c_char_p, c.c_uint32, _out]
    delay = 0.02
    status = _AGAIN
    while True:
        wait_ms = _wait_ms(deadline)
        if not wait_ms:
            break
        status = attempt(target, hex24, wait_ms, c.byref(ptr))
        if status not in (DISCONNECTED, OFFLINE, NOT_FOUND, _AGAIN):
            return status
        if status != _AGAIN:
            sleep(min(delay, _wait_ms(deadline) / 1000))
            delay = min(0.2, delay * 2)
    if status == _AGAIN:
        raise Error(DISCONNECTED, "trobotd did not respond before timeout")
    return status


class Board(_Handle):
    """按名称或 UID 打开板子。timeout 为首次连接的等待秒数，默认只尝试一次。"""

    def __init__(self, name=None, *, uid=None, timeout=0):
        if name is not None and uid is not None:
            raise ValueError("specify only one of name and uid")
        ptr = _handle()
        if timeout != 0:
            status = _wait_open(name, uid, timeout, ptr)
        elif uid is not None:
            status = _lib.trobot_open_uid(_text(uid), c.byref(ptr))
        elif name is not None:
            status = _lib.trobot_open(_text(name), c.byref(ptr))
        else:
            status = _lib.trobot_open_single(c.byref(ptr))
        if status == NOT_FOUND:
            raise Error(status, f"board {uid or name!r} not found, see trobot.devices()")
        _check(status)
        super().__init__(ptr, _lib.trobot_board_close)
        self._schemas = {}
        self._channels = WeakSet()
        self._readers = {}
        self._callbacks = {}
        self._on_connect = self._on_disconnect = self._on_write_failed = None
        self._spinning = Lock()
        self._reading = Lock()
        self._waiting = Condition(self._lock)
        self._waiters = 0
        self._closing = False

    def close(self):
        if self._pid != getpid():
            return
        self._closing = True
        with self._waiting, ExitStack() as stack:
            self._waiting.wait_for(lambda: self._waiters == 0)
            stack.callback(super().close)
            for channel in list(self._channels):
                stack.callback(channel.close)

    def _wait(self, fn, *args):
        # 只读等待可并发。保持指针有效，同时让其他线程继续分发回调和查询字段表。
        with self._guard():
            if self._closing:
                return None
            self._waiters += 1
        try:
            return fn(self._ptr, *args)
        finally:
            with self._waiting:
                self._waiters -= 1
                if self._closing and not self._waiters:
                    self._waiting.notify_all()

    def channels(self):
        result = []

        @_channel_fn
        def visit(ctx, direction, name, size):
            result.append(Channel(name.decode(), "tx" if direction == TX else "rx", size))

        _check(self._call(_lib.trobot_channels, visit, None))
        return result

    def wait_channel(self, name, *, direction="tx", timeout=None):
        """等原板上的通道出现，超时返回 False。timeout 以秒计，0 只查询一次。"""
        direction = _direction(direction)
        name = _text(name)
        deadline = _deadline(timeout)
        wait = _lib.trobot_wait_channel
        wait.argtypes = [_handle, c.c_int, c.c_char_p, c.c_uint32]
        while not self._closing:
            status = self._wait(wait, direction, name, _wait_ms(deadline))
            if status is None:
                break
            if status != _AGAIN:
                _check(status)
                return True
            if deadline is not None and monotonic() >= deadline:
                return False
        raise ValueError("closed board")

    def schema(self, name, *, direction=None):
        """返回字段名到类型的映射。收发通道同名时指定 direction="tx" 或 "rx"。"""
        if direction is None:
            matches = [ch.direction for ch in self.channels() if ch.name == name]
            if not matches:
                raise Error(NOT_FOUND, f"no channel {name!r}, see board.channels()")
            if len(matches) > 1:
                raise ValueError(f"{name!r} has both TX and RX, specify direction='tx' or 'rx'")
            direction = matches[0]
        schema = self._schema(_direction(direction), name)
        result = {}
        for field, (layout, _, count) in schema.fields.items():
            kind = _FIELD_TYPES[layout.format[-1]]
            result[field] = kind if count == 1 else f"{kind}[{count}]"
        return result

    def _check_channel(self, status, direction, name, size=None):
        if not status:
            return
        if status == BUSY:
            raise Error(status, f"channel {name!r} busy")
        if status not in (NOT_FOUND, SIZE):
            raise Error(status)
        label = "tx" if direction == TX else "rx"
        try:
            sizes = {ch.direction: ch.size for ch in self.channels() if ch.name == name}
        except (Error, ValueError):
            raise Error(status) from None
        if status == SIZE:
            if label in sizes and size is not None:
                raise Error(status, f"{name!r} expects {sizes[label]} bytes, got {size}")
            raise Error(status)
        if sizes and label not in sizes:
            if direction == TX:
                raise Error(status, f"{name!r} is RX, use board.send() or board.observe()")
            raise Error(status, f"{name!r} is TX, use board.recv() or board.subscribe()")
        raise Error(status, f"no {label.upper()} channel {name!r}, see board.channels()")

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

    def _layout(self, direction, name, size):
        if size is None:
            schema = self._schema(direction, name)
            return schema.size, schema
        layout = size if isinstance(size, Struct) else None
        if layout is not None:
            if not layout.format.startswith("<"):
                raise ValueError("expected a little-endian struct format starting with '<'")
            size = layout.size
        if not isinstance(size, int) or not 1 <= size <= 65535:
            raise ValueError("expected a positive 16-bit channel size")
        return size, layout

    def subscribe(self, name, callback=None, *, depth=1, size=None):
        """订阅板端数据。回调在调用 spin 的线程执行。"""
        return self._subscribe(TX, name, callback, depth, size)

    def observe(self, name, callback=None, *, depth=1, size=None):
        """观察已在 trobotd 入队的指令。"""
        return self._subscribe(RX, name, callback, depth, size)

    def _subscribe(self, direction, name, callback, depth, size):
        with self._guard():
            size, layout = self._layout(direction, name, size)
            reader = Subscription(self, direction, name, size, layout, callback, depth)
            self._channels.add(reader)
            return reader

    def unsubscribe(self, name):
        """关闭此 Board 在指定 TX 通道上的所有订阅，包括 recv 的缓存。"""
        with self._guard():
            for reader in list(self._channels):
                if isinstance(reader, Subscription) and reader._direction == TX and reader._name == name:
                    reader.close()

    def _recv_raw(self, timeout):
        self._guard()
        deadline = _deadline(timeout)
        if not self._reading.acquire(blocking=False):
            raise RuntimeError("another raw recv() is pending on this board")
        try:
            data = c.create_string_buffer(_MAX_PAYLOAD)
            size = c.c_size_t()
            while not self._closing:
                status = self._wait(_lib.trobot_read, data, len(data), c.byref(size), _wait_ms(deadline))
                if status is None:
                    break
                if status == _AGAIN:
                    if deadline is not None and monotonic() >= deadline:
                        return None
                    continue
                _check(status)
                return data[:size.value]
            raise ValueError("closed board")
        finally:
            self._reading.release()

    def _send_raw(self, data):
        data = data if isinstance(data, bytes) else memoryview(data).tobytes()
        request = c.c_uint32()
        status = self._call(_lib.trobot_write, data, len(data), c.byref(request))
        if status == SIZE:
            raise Error(SIZE, f"got {len(data)} bytes, expected 1–2044 on USB Bulk or 1–480 on CDC/UART")
        _check(status)
        return request.value

    def recv(self, name=None, *, timeout=None):
        """按顺序取一条 bytes，指定通道时取最新未读帧。timeout 以秒计，超时返回 None。"""
        if name is None:
            return self._recv_raw(timeout)
        with self._guard():
            reader = self._readers.get(name)
            if reader is None:
                reader = self.subscribe(name)
                self._readers[name] = reader
        return reader.recv(timeout=timeout)

    def send(self, name_or_data, /, *args, **fields):
        """send(data) 直接发字节，send(name, ...) 向具名通道发字段或整帧字节。返回请求号。"""
        if not isinstance(name_or_data, str):
            if args or fields:
                raise TypeError("send(data) takes a single byte buffer, use send(name, ...) for a channel")
            return self._send_raw(name_or_data)
        name = name_or_data
        schema = self._schema(RX, name)
        data = schema.encode(args, fields)
        request = c.c_uint32()
        status = self._call(_lib.trobot_send_once, _text(name), schema.generation, data, len(data), c.byref(request))
        self._check_channel(status, RX, name, len(data))
        return request.value

    def publisher(self, name, *, size=None):
        with self._guard():
            size, layout = self._layout(RX, name, size)
            publisher = Publisher(self, name, size, layout)
            self._channels.add(publisher)
            return publisher

    def on_connect(self, callback):
        """连接恢复时调用 callback()。"""
        self._on_connect = callback

    def on_disconnect(self, callback):
        """设备离线或服务断开时调用 callback()。"""
        self._on_disconnect = callback

    def on_write_failed(self, callback):
        """已入队的指令下发失败时调用 callback(request)。"""
        self._on_write_failed = callback

    def poll_event(self):
        event = Event()
        status = self._call(_lib.trobot_poll_event, c.byref(event))
        if status == _AGAIN:
            return None
        _check(status)
        return event

    def _take_callback(self, watch):
        if watch:
            reader = self._callbacks.get(watch)
            if reader is None:
                return None
            data = reader.recv(timeout=0)
            if data is None:
                return None
            return reader._callback, (data,)

        event = self.poll_event()
        if event is None:
            return None
        if event.kind == WRITE_FAILED:
            if self._on_write_failed is None:
                raise RuntimeError(f"trobot write {event.request} failed")
            return self._on_write_failed, (event.request,)
        callback = self._on_connect if event.kind == ONLINE else self._on_disconnect
        return callback, ()

    def spin_once(self, timeout=None):
        """等待并处理一次通知。超时或 Board 关闭时返回 False。"""
        self._guard()
        deadline = _deadline(timeout)
        if not self._spinning.acquire(blocking=False):
            raise RuntimeError("this board is already spinning")
        try:
            ready = c.c_size_t()
            while not self._closing:
                status = self._wait(_lib.trobot_wait_ready, _wait_ms(deadline), c.byref(ready))
                if status is None:
                    return False
                if status == _AGAIN:
                    if deadline is not None and monotonic() >= deadline:
                        return False
                    continue
                _check(status)
                with self._lock:
                    if self._closing:
                        return False
                    item = self._take_callback(ready.value)
                if item is None:
                    continue
                callback, args = item
                if callback is not None:
                    callback(*args)
                return True
            return False
        finally:
            self._spinning.release()

    def spin(self):
        """在当前线程分发回调，直到 Board 关闭。"""
        while self.spin_once():
            pass
