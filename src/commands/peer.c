// Use the SDK's socket_fdinfo layout. Rust libc exposes proc_pidfdinfo
// but not this structure or its nested protocol unions.
#include <libproc.h>
#include <netinet/in.h>
#include <stdbool.h>
#include <sys/proc_info.h>

bool cognix_accepted_tcp(int pid, int fd, uint16_t server, uint16_t client) {
    struct socket_fdinfo info;
    if (proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, &info, sizeof(info)) != sizeof(info))
        return false;
    const struct socket_info *s = &info.psi;
    const struct tcp_sockinfo *tcp = &s->soi_proto.pri_tcp;
    const struct in_sockinfo *ip = &tcp->tcpsi_ini;
    return s->soi_kind == SOCKINFO_TCP && tcp->tcpsi_state == TSI_S_ESTABLISHED &&
           (ip->insi_vflag & INI_IPV4) &&
           ip->insi_lport == htons(server) && ip->insi_fport == htons(client) &&
           ip->insi_laddr.ina_46.i46a_addr4.s_addr == htonl(INADDR_LOOPBACK) &&
           ip->insi_faddr.ina_46.i46a_addr4.s_addr == htonl(INADDR_LOOPBACK);
}
