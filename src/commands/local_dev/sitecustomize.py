"""Adopt host-bound loopback sockets without enabling native binds."""
import functools
import os
import socket
import weakref

_bind = socket.socket.bind
_listen = socket.socket.listen
_directory = os.path.dirname(__file__)
_bound = weakref.WeakKeyDictionary()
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
            _bound[sock] = channel
        finally:
            os.close(fds[0])
    except BaseException:
        channel.close()
        raise


def _loopback_listen(sock, backlog=socket.SOMAXCONN):
    channel = _bound.pop(sock, None)
    if channel is not None:
        with channel:
            # Ask the host to listen on the shared socket, then wait for
            # it to drop its copy before returning control to the caller.
            channel.sendall(b"\x01")
            reply = channel.recv(1)
            if reply:
                raise OSError(reply[0], os.strerror(reply[0]))
            _listeners.add(sock)
    elif sock not in _listeners or sock.fileno() == -1:
        return _listen(sock, backlog)


def _release_binding(method):
    @functools.wraps(method)
    def release(sock, *args, **kwargs):
        channel = _bound.pop(sock, None)
        if channel is not None:
            # EOF without a listen request releases the host's copy.
            with channel:
                channel.shutdown(socket.SHUT_WR)
                channel.recv(1)
        return method(sock, *args, **kwargs)
    return release


socket.socket.bind = _loopback_bind
socket.socket.listen = _loopback_listen
socket.socket.connect = _release_binding(socket.socket.connect)
socket.socket.connect_ex = _release_binding(socket.socket.connect_ex)
socket.socket.close = _release_binding(socket.socket.close)
socket.socket.detach = _release_binding(socket.socket.detach)
