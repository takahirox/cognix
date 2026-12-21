"""Adopt host-created loopback listeners without enabling native binds."""
import os
import socket
import weakref

_bind = socket.socket.bind
_listen = socket.socket.listen
_directory = os.path.dirname(__file__)
_listeners = weakref.WeakSet()


def _loopback_bind(sock, address):
    if (sock.type != socket.SOCK_STREAM or not isinstance(address, tuple)
            or len(address) < 2 or not isinstance(address[1], int)
            or not 0 <= address[1] <= 65535 or sock.getsockname()[1] != 0):
        return _bind(sock, address)
    if sock.family == socket.AF_INET and address[0] in ("127.0.0.1", "localhost"):
        family = 4
    elif sock.family == socket.AF_INET6 and address[0] in ("::1", "localhost"):
        family = 6
    else:
        return _bind(sock, address)
    with socket.socket(socket.AF_UNIX) as channel:
        channel.connect(os.path.join(_directory, "claim"))
        channel.sendall(bytes([family]) + address[1].to_bytes(2, "big"))
        reply, fds, _, _ = socket.recv_fds(channel, 1, 1)
        if not fds:
            if reply:
                raise OSError(reply[0], os.strerror(reply[0]))
            raise OSError("Loopback socket unavailable")
        try:
            # Confirm receipt and wait for the host to drop its copy.
            channel.sendall(b"\x01")
            if channel.recv(1):
                raise OSError("Unexpected loopback socket reply")
            os.dup2(fds[0], sock.fileno(), inheritable=False)
            sock.settimeout(sock.gettimeout())
            _listeners.add(sock)
        finally:
            os.close(fds[0])


def _loopback_listen(sock, backlog=socket.SOMAXCONN):
    if sock not in _listeners or sock.fileno() == -1:
        return _listen(sock, backlog)


socket.socket.bind = _loopback_bind
socket.socket.listen = _loopback_listen
