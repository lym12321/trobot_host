"""Linux trobotd 客户端。通道按字节数或小端 struct.Struct 绑定。"""
import ctypes as c
from os import getpid
from pathlib import Path
from struct import Struct
from threading import Lock
from typing import NamedTuple, Union
from weakref import finalize

TX, RX = 0, 1
QUEUE, LATEST = 0, 1
WENT_OFFLINE, ONLINE, WRITE_FAILED = 0, 1, 2
_AGAIN = -1


class Sample(NamedTuple):
    data: Union[bytes, tuple]
    generation: int
    host_mono_ns: int
    skipped: int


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
_lib.trobot_error_string.argtypes = [c.c_int]
_lib.trobot_error_string.restype = c.c_char_p
_lib.trobot_open.argtypes = [c.c_char_p, _out]
_lib.trobot_open_uid.argtypes = [c.c_char_p, _out]
_lib.trobot_poll_event.argtypes = [_handle, c.POINTER(Event)]
_lib.trobot_receiver_open.argtypes = [_handle, c.c_int, c.c_char_p, c.c_size_t, c.c_int, _out]
_lib.trobot_sample.argtypes = [_handle, c.c_void_p, c.c_size_t, c.POINTER(_Info), c.c_int]
_lib.trobot_sender_open.argtypes = [_handle, c.c_char_p, c.c_size_t, _out]
_lib.trobot_send.argtypes = [_handle, c.c_char_p, c.c_size_t, c.POINTER(c.c_uint32)]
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
        self._lock = Lock()

    def _call(self, fn, *args):
        if self._pid != getpid():
            raise ValueError("inherited handle, open a new board in this process")
        # ctypes 调用会释放 GIL，同一指针的使用与释放必须互斥。
        with self._lock:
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
    def __init__(self, ptr, size, layout):
        super().__init__(ptr, _lib.trobot_receiver_close)
        self._size = size
        self._layout = layout

    def sample(self, *, wait=True):
        data = c.create_string_buffer(self._size)
        info = _Info()
        status = self._call(_lib.trobot_sample, data, self._size, c.byref(info), int(wait))
        if status == _AGAIN:
            return None
        _check(status)
        payload = data.raw if self._layout is None else self._layout.unpack(data)
        return Sample(payload, info.generation, info.host_mono_ns, info.skipped)

    def recv(self, *, wait=True):
        frame = self.sample(wait=wait)
        return None if frame is None else frame.data


class Sender(_Handle):
    def __init__(self, ptr, layout):
        super().__init__(ptr, _lib.trobot_sender_close)
        self._layout = layout

    def send(self, data):
        """返回 trobotd 入队请求号。关闭最后一个 Writer 会撤销尚未提交的指令。"""
        if self._layout is not None:
            data = self._layout.pack(*data)
        elif not isinstance(data, bytes):
            data = memoryview(data).tobytes()
        request = c.c_uint32()
        _check(self._call(_lib.trobot_send, data, len(data), c.byref(request)))
        return request.value


class Board(_Handle):
    def __init__(self, name=None, *, uid=None):
        if (name is None) == (uid is None):
            raise ValueError("specify either name or uid")
        ptr = _handle()
        if uid is None:
            _check(_lib.trobot_open(_text(name), c.byref(ptr)))
        else:
            _check(_lib.trobot_open_uid(_text(uid), c.byref(ptr)))
        super().__init__(ptr, _lib.trobot_board_close)

    def receiver(self, direction, name, size, mode=QUEUE):
        if direction not in (TX, RX) or mode not in (QUEUE, LATEST):
            raise ValueError("invalid direction or mode")
        size, layout = _layout(size)
        ptr = _handle()
        _check(self._call(_lib.trobot_receiver_open, direction, _text(name), size, mode, c.byref(ptr)))
        return Receiver(ptr, size, layout)

    def sender(self, name, size):
        size, layout = _layout(size)
        ptr = _handle()
        _check(self._call(_lib.trobot_sender_open, _text(name), size, c.byref(ptr)))
        return Sender(ptr, layout)

    def poll_event(self):
        event = Event()
        status = self._call(_lib.trobot_poll_event, c.byref(event))
        if status == _AGAIN:
            return None
        _check(status)
        return event
