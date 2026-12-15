"""Use a host-bound TCP descriptor for the selected loopback bind."""
import os
import socket

_port = int("@PORT@")
_bind = socket.socket.bind
_directory = os.path.dirname(__file__)


def _loopback_bind(sock, address):
    if (sock.type != socket.SOCK_STREAM or not isinstance(address, tuple)
            or len(address) < 2 or address[1] != _port):
        return _bind(sock, address)
    if sock.family == socket.AF_INET and address[0] == "127.0.0.1":
        endpoint = "v4"
    elif sock.family == socket.AF_INET6 and address[0] == "::1":
        endpoint = "v6"
    else:
        return _bind(sock, address)
    with socket.socket(socket.AF_UNIX) as channel:
        channel.connect(os.path.join(_directory, endpoint))
        _, fds, _, _ = socket.recv_fds(channel, 1, 1)
        if not fds:
            raise OSError("Loopback socket unavailable")
        try:
            # Confirm receipt and wait for the host to drop its copy.
            channel.sendall(b"\x01")
            if channel.recv(1):
                raise OSError("Unexpected loopback socket reply")
            os.dup2(fds[0], sock.fileno(), inheritable=False)
            sock.settimeout(sock.gettimeout())
        finally:
            os.close(fds[0])


socket.socket.bind = _loopback_bind
