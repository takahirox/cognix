// Use the SDK's socket_fdinfo layout. Rust libc exposes proc_pidfdinfo
// but not this structure or its nested protocol unions.
#include <libproc.h>
#include <netinet/in.h>
#include <stdbool.h>
#include <string.h>
#include <sys/un.h>
#include <sys/proc_info.h>

// Report only listeners reachable through a numeric loopback address.
// A wildcard listener is probed over loopback too, never over a LAN address.
int cognix_tcp_listener(int pid, int fd, uint16_t *port) {
    struct socket_fdinfo info;
    if (proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, &info, sizeof(info)) != sizeof(info))
        return 0;
    const struct socket_info *s = &info.psi;
    const struct tcp_sockinfo *tcp = &s->soi_proto.pri_tcp;
    const struct in_sockinfo *ip = &tcp->tcpsi_ini;
    if (s->soi_kind != SOCKINFO_TCP || tcp->tcpsi_state != TSI_S_LISTEN || !ip->insi_lport)
        return 0;
    *port = ntohs(ip->insi_lport);
    if (ip->insi_vflag & INI_IPV6) {
        const struct in6_addr *addr = &ip->insi_laddr.ina_6;
        if (IN6_IS_ADDR_LOOPBACK(addr) || IN6_IS_ADDR_UNSPECIFIED(addr))
            return AF_INET6;
    }
    if (ip->insi_vflag & INI_IPV4) {
        uint32_t addr = ntohl(ip->insi_laddr.ina_46.i46a_addr4.s_addr);
        if (addr == INADDR_LOOPBACK || addr == INADDR_ANY)
            return AF_INET;
    }
    return 0;
}

bool cognix_connected_tcp(int pid, int fd, uint16_t local, uint16_t remote, bool client, bool ipv6) {
    struct socket_fdinfo info;
    if (proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, &info, sizeof(info)) != sizeof(info))
        return false;
    const struct socket_info *s = &info.psi;
    const struct tcp_sockinfo *tcp = &s->soi_proto.pri_tcp;
    const struct in_sockinfo *ip = &tcp->tcpsi_ini;
    // A relay client may send its FIN immediately and still await a response.
    // Keep local server probes restricted to established connections.
    bool loopback = ipv6
        ? (ip->insi_vflag & INI_IPV6) &&
          IN6_IS_ADDR_LOOPBACK(&ip->insi_laddr.ina_6) &&
          IN6_IS_ADDR_LOOPBACK(&ip->insi_faddr.ina_6)
        : (ip->insi_vflag & INI_IPV4) &&
          ip->insi_laddr.ina_46.i46a_addr4.s_addr == htonl(INADDR_LOOPBACK) &&
          ip->insi_faddr.ina_46.i46a_addr4.s_addr == htonl(INADDR_LOOPBACK);
    return s->soi_kind == SOCKINFO_TCP &&
           (tcp->tcpsi_state == TSI_S_ESTABLISHED ||
            (client && (tcp->tcpsi_state == TSI_S_FIN_WAIT_1 ||
                        tcp->tcpsi_state == TSI_S_FIN_WAIT_2))) &&
           loopback && ip->insi_lport == htons(local) && ip->insi_fport == htons(remote);
}

// A Unix connection carries one descriptor, never request-supplied addresses.
int cognix_peer_pid(int fd) {
    pid_t pid = 0;
    socklen_t len = sizeof(pid);
    if (getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, &pid, &len) || len != sizeof(pid))
        return -1;
    return pid;
}

bool cognix_send_socket(int fd, int socket) {
    char byte = 0;
    struct iovec data = { &byte, 1 };
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; } control = {0};
    struct msghdr msg = { .msg_iov = &data, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes) };
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_RIGHTS;
    header->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(header), &socket, sizeof(socket));
    return sendmsg(fd, &msg, MSG_DONTWAIT | MSG_NOSIGNAL) == 1;
}
