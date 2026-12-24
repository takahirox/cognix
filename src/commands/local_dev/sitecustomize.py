"""Adopt host-bound loopback sockets without enabling native binds."""
import functools
import os
import socket
import threading
import weakref

_init = socket.socket.__init__
_bind = socket.socket.bind
_detach = socket.socket.detach
_listen = socket.socket.listen
_getaddrinfo = socket.getaddrinfo
_gethostbyname = socket.gethostbyname
_directory = os.path.dirname(__file__)
_bound = weakref.WeakKeyDictionary()
_pending = weakref.WeakValueDictionary()
_detached = {}
_loopbacks = {socket.AF_INET: "127.0.0.1", socket.AF_INET6: "::1"}
_TCP_CONNECTION_INFO = getattr(socket, "TCP_CONNECTION_INFO", 0x106)
_TCPS_CLOSED = b"\x00"
_TCPS_LISTEN = b"\x01"


class _Binding:
    """All wrappers of a bound socket share one pending host handoff."""

    def __init__(self, channel, sock):
        self.channel = channel
        self.sockets = weakref.WeakSet()
        self.lock = threading.Lock()
        self.address = sock.getsockname()
        _pending[self.address] = self
        self.attach(sock)

    def attach(self, sock):
        self.sockets.add(sock)
        _bound[sock] = self

    def release_if_unused(self):
        if not self.sockets and self not in _detached.values():
            self.finish(listen=False)

    def finish(self, *, listen):
        with self.lock:
            if self.channel is None:
                return
            del _pending[self.address]
            with self.channel as channel:
                self.channel = None
                # EOF releases the host's copy. Wait for it to close before
                # returning so callers can immediately reuse the port.
                if listen:
                    channel.sendall(b"\x01")
                else:
                    channel.shutdown(socket.SHUT_WR)
                reply = channel.recv(1)
                if reply:
                    raise OSError(reply[0], os.strerror(reply[0]))


def _loopback_getaddrinfo(host, port, family=0, type=0, proto=0, flags=0):
    # create_connection tries each result. Keep service and socket type
    # handling in Python's resolver without needing DNS for localhost.
    if host in ("localhost", b"localhost") and not flags & socket.AI_NUMERICHOST:
        if family == socket.AF_UNSPEC:
            return [result for af, ip in _loopbacks.items()
                    for result in _getaddrinfo(ip, port, af, type, proto, flags)]
        host = _loopbacks.get(family, host)
    return _getaddrinfo(host, port, family, type, proto, flags)


def _loopback_gethostbyname(host, /):
    if host in ("localhost", b"localhost"):
        return _loopbacks[socket.AF_INET]
    return _gethostbyname(host)


def _loopback_bind(sock, address):
    if (sock.type != socket.SOCK_STREAM or not isinstance(address, tuple)
            or len(address) < 2 or not isinstance(address[1], int)
            or not 0 <= address[1] <= 65535 or sock.getsockname()[1] != 0):
        return _bind(sock, address)
    ip = _loopbacks.get(sock.family)
    if ip is None or address[0] not in (ip, ip.encode(), "localhost", b"localhost"):
        return _bind(sock, address)
    family = 4 if sock.family == socket.AF_INET else 6
    channel = socket.socket(socket.AF_UNIX)
    try:
        channel.connect(os.path.join(_directory, "claim"))
        try:
            channel.sendall(bytes([family]) + address[1].to_bytes(2, "big"))
        except BrokenPipeError:
            # A full broker can send EMFILE and close before our write.
            if not channel.recv(1, socket.MSG_PEEK):
                raise
        reply, fds, _, _ = socket.recv_fds(channel, 1, 1)
        if not fds:
            if reply:
                raise OSError(reply[0], os.strerror(reply[0]))
            raise OSError("Loopback socket unavailable")
        try:
            os.dup2(fds[0], sock.fileno(), inheritable=False)
            sock.settimeout(sock.gettimeout())
            _Binding(channel, sock)
        finally:
            os.close(fds[0])
    except BaseException:
        channel.close()
        raise


@functools.wraps(_init)
def _loopback_init(sock, family=-1, type=-1, proto=-1, fileno=None):
    _init(sock, family, type, proto, fileno)
    # dup(), fromfd() and SSL wrappers all construct a socket from an fd.
    # The host reserves the endpoint until the handoff completes. Descriptor
    # numbers alone can be reused and copies have different numbers.
    if fileno is None:
        return
    try:
        if not _pending or sock.family not in _loopbacks or sock.type != socket.SOCK_STREAM:
            return
        binding = _pending.get(sock.getsockname())
        # An accepted connection from an earlier server can still have
        # this local address after the port has been rebound.
        if binding is not None and _tcp_state(sock) == _TCPS_CLOSED:
            binding.attach(sock)
    except OSError:
        pass
    finally:
        # The new wrapper owns the fd even if a sibling already listened.
        _detached.pop(sock.fileno(), None)


def _loopback_detach(sock):
    fd = _detach(sock)
    binding = _bound.pop(sock, None)
    if binding is not None and binding.channel is not None:
        binding.sockets.discard(sock)
        # SSL wraps the same fd before detaching the original socket.
        if not any(other.fileno() == fd for other in binding.sockets):
            _detached[fd] = binding
    return fd


def _close_fd(method):
    @functools.wraps(method)
    def close(fd):
        binding = _detached.pop(fd, None)
        try:
            return method(fd)
        finally:
            if binding is not None:
                binding.release_if_unused()
    return close


def _tcp_state(sock):
    # Darwin exposes tcpi_state in the first byte of TCP_CONNECTION_INFO
    # and does not support getsockopt(SO_ACCEPTCONN).
    return sock.getsockopt(socket.IPPROTO_TCP, _TCP_CONNECTION_INFO, 1)


def _is_loopback_listener(sock):
    if sock.family not in _loopbacks or sock.type != socket.SOCK_STREAM:
        return False
    try:
        return (sock.getsockname()[0] == _loopbacks[sock.family]
                and _tcp_state(sock) == _TCPS_LISTEN)
    except OSError:
        return False


def _loopback_listen(sock, backlog=socket.SOMAXCONN):
    binding = _bound.get(sock)
    if binding is not None:
        binding.finish(listen=True)
    if not _is_loopback_listener(sock):
        return _listen(sock, backlog)


def _release_binding(method, *, connecting=False):
    @functools.wraps(method)
    def release(sock, *args, **kwargs):
        binding = _bound.pop(sock, None)
        if binding is not None:
            binding.sockets.discard(sock)
            if connecting:
                binding.finish(listen=False)
            else:
                binding.release_if_unused()
        # Direct connect and connect_ex resolve names in C, bypassing getaddrinfo above.
        if connecting and sock.family in _loopbacks and len(args) == 1:
            address = args[0]
            if isinstance(address, tuple) and address and address[0] in ("localhost", b"localhost"):
                args = ((_loopbacks[sock.family], *address[1:]),)
        return method(sock, *args, **kwargs)
    return release


socket.getaddrinfo = _loopback_getaddrinfo
socket.gethostbyname = _loopback_gethostbyname
socket.socket.__init__ = _loopback_init
socket.socket.bind = _loopback_bind
socket.socket.listen = _loopback_listen
socket.socket.connect = _release_binding(socket.socket.connect, connecting=True)
socket.socket.connect_ex = _release_binding(socket.socket.connect_ex, connecting=True)
socket.socket.close = _release_binding(socket.socket.close)
socket.socket.detach = _loopback_detach
socket.close = _close_fd(socket.close)
os.close = _close_fd(os.close)
