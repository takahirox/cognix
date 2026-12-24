// A minimal Node-API addon for recvmsg(SCM_RIGHTS), unavailable in node:net.
// Use only these stable ABI functions so building Cognix needs no Node SDK.
#include <sys/socket.h>
#include <sys/un.h>
#include <errno.h>
#include <fcntl.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

typedef struct napi_env__ *napi_env;
typedef struct napi_value__ *napi_value;
typedef struct napi_callback_info__ *napi_callback_info;
typedef napi_value (*napi_callback)(napi_env, napi_callback_info);
extern int napi_create_function(napi_env, const char *, size_t, napi_callback, void *, napi_value *);
extern int napi_get_cb_info(napi_env, napi_callback_info, size_t *, napi_value *, napi_value *, void **);
extern int napi_get_value_string_utf8(napi_env, napi_value, char *, size_t, size_t *);
extern int napi_get_value_int32(napi_env, napi_value, int32_t *);
extern int napi_get_value_bool(napi_env, napi_value, bool *);
extern int napi_create_int32(napi_env, int32_t, napi_value *);

extern int napi_set_named_property(napi_env, napi_value, const char *, napi_value);

// No received or accepted socket should survive exec.
static napi_value adopt(napi_env env, int fd) {
    napi_value result;
    if (fd >= 0 && (fcntl(fd, F_SETFD, FD_CLOEXEC) < 0 ||
                    fcntl(fd, F_SETFL, O_NONBLOCK) < 0)) {
        int error = errno;
        close(fd);
        fd = -error;
    }
    if (napi_create_int32(env, fd, &result)) {
        if (fd >= 0) close(fd);
        return NULL;
    }
    return result;
}

static int receive_fd(int channel, bool listener) {
    unsigned char byte;
    struct iovec data = { &byte, 1 };
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; } control = {0};
    struct msghdr msg = { .msg_iov = &data, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes) };
    if (recvmsg(channel, &msg, 0) != 1) return -EIO;
    if (byte) return -byte;
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    if (!header || header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_RIGHTS ||
        header->cmsg_len != CMSG_LEN(sizeof(int))) return -EIO;
    int fd;
    memcpy(&fd, CMSG_DATA(header), sizeof(fd));
    // A client needs only the bind. Send EOF instead of asking the host
    // to listen, then wait for it to drop its copy in either case.
    byte = 1;
    bool sent = listener ? send(channel, &byte, 1, MSG_NOSIGNAL) == 1
                         : shutdown(channel, SHUT_WR) == 0;
    ssize_t status = sent ? recv(channel, &byte, 1, 0) : -1;
    if (status == 0) return fd;
    close(fd);
    return status == 1 && byte ? -byte : -EIO;
}

static napi_value claim(napi_env env, napi_callback_info info) {
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    size_t count = 4;
    napi_value args[4];
    int32_t family, port;
    bool listener;
    if (napi_get_cb_info(env, info, &count, args, NULL, NULL) || count != 4 ||
        napi_get_value_string_utf8(env, args[0], address.sun_path, sizeof(address.sun_path), NULL) ||
        napi_get_value_int32(env, args[1], &family) || napi_get_value_int32(env, args[2], &port) ||
        napi_get_value_bool(env, args[3], &listener))
        return NULL;
    unsigned char request[] = {family, port >> 8, port};
    int fd = -EIO;
    int channel = socket(AF_UNIX, SOCK_STREAM, 0);
    if (channel >= 0) {
        if (!connect(channel, (struct sockaddr *)&address, sizeof(address))) {
            ssize_t sent = send(channel, request, sizeof(request), MSG_NOSIGNAL);
            // A full broker can send EMFILE and close before our write.
            if (sent == sizeof(request) || (sent < 0 && errno == EPIPE))
                fd = receive_fd(channel, listener);
        }
        close(channel);
    }
    return adopt(env, fd);
}

// libuv normally calls listen() again even for a listening descriptor.
// Accept from the host listener directly, keeping that syscall denied.
static napi_value accept_client(napi_env env, napi_callback_info info) {
    size_t count = 1;
    napi_value arg;
    int32_t server;
    if (napi_get_cb_info(env, info, &count, &arg, NULL, NULL) || count != 1 ||
        napi_get_value_int32(env, arg, &server))
        return NULL;
    int fd = accept(server, NULL, NULL);
    return adopt(env, fd < 0 ? -errno : fd);
}

napi_value napi_register_module_v1(napi_env env, napi_value exports) {
    napi_value function;
    if (napi_create_function(env, "claim", 5, claim, NULL, &function) ||
        napi_set_named_property(env, exports, "claim", function) ||
        napi_create_function(env, "accept", 6, accept_client, NULL, &function) ||
        napi_set_named_property(env, exports, "accept", function)) return NULL;
    return exports;
}
