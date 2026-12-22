"""Adopt host-bound loopback sockets without enabling native binds."""
import functools
import os
import socket
import threading
import weakref

_bind = socket.socket.bind
_dup = socket.socket.dup
_listen = socket.socket.listen
_getaddrinfo = socket.getaddrinfo
_gethostbyname = socket.gethostbyname
_directory = os.path.dirname(__file__)
_bound = weakref.WeakKeyDictionary()
_loopbacks = {socket.AF_INET: "127.0.0.1", socket.AF_INET6: "::1"}


class _Binding:
    """All dup() copies share one host handoff and one listen state."""

    def __init__(self, channel):
        self.channel = channel
        self.sockets = weakref.WeakSet()
        self.listening = False
        self.lock = threading.Lock()

    def attach(self, sock):
        self.sockets.add(sock)
        _bound[sock] = self

    def finish(self, *, listen):
        with self.lock:
            if self.channel is None:
                return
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
                self.listening = listen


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
        channel.sendall(bytes([family]) + address[1].to_bytes(2, "big"))
        reply, fds, _, _ = socket.recv_fds(channel, 1, 1)
        if not fds:
            if reply:
                raise OSError(reply[0], os.strerror(reply[0]))
            raise OSError("Loopback socket unavailable")
        try:
            os.dup2(fds[0], sock.fileno(), inheritable=False)
            sock.settimeout(sock.gettimeout())
            _Binding(channel).attach(sock)
        finally:
            os.close(fds[0])
    except BaseException:
        channel.close()
        raise


def _loopback_dup(sock):
    duplicate = _dup(sock)
    binding = _bound.get(sock)
    if binding is not None:
        binding.attach(duplicate)
    return duplicate


def _loopback_listen(sock, backlog=socket.SOMAXCONN):
    binding = _bound.get(sock)
    if binding is not None:
        binding.finish(listen=True)
    if binding is None or not binding.listening or sock.fileno() == -1:
        return _listen(sock, backlog)


def _release_binding(method, *, connecting=False):
    @functools.wraps(method)
    def release(sock, *args, **kwargs):
        binding = _bound.pop(sock, None)
        if binding is not None:
            binding.sockets.discard(sock)
            if connecting or not binding.sockets:
                binding.finish(listen=False)
        # Direct connect and connect_ex resolve names in C, bypassing getaddrinfo above.
        if connecting and sock.family in _loopbacks and len(args) == 1:
            address = args[0]
            if isinstance(address, tuple) and address and address[0] in ("localhost", b"localhost"):
                args = ((_loopbacks[sock.family], *address[1:]),)
        return method(sock, *args, **kwargs)
    return release


socket.getaddrinfo = _loopback_getaddrinfo
socket.gethostbyname = _loopback_gethostbyname
socket.socket.bind = _loopback_bind
socket.socket.dup = _loopback_dup
socket.socket.listen = _loopback_listen
socket.socket.connect = _release_binding(socket.socket.connect, connecting=True)
socket.socket.connect_ex = _release_binding(socket.socket.connect_ex, connecting=True)
socket.socket.close = _release_binding(socket.socket.close)
socket.socket.detach = _release_binding(socket.socket.detach)
