// A minimal Node-API addon for recvmsg(SCM_RIGHTS), unavailable in node:net.
// Use only these stable ABI functions so building Cognix needs no Node SDK.
#include <sys/socket.h>
#include <sys/un.h>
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
extern int napi_create_int32(napi_env, int32_t, napi_value *);

static int receive_fd(int channel) {
    char byte;
    struct iovec data = { &byte, 1 };
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; } control = {0};
    struct msghdr msg = { .msg_iov = &data, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes) };
    if (recvmsg(channel, &msg, 0) != 1) return -1;
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    if (!header || header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_RIGHTS ||
        header->cmsg_len != CMSG_LEN(sizeof(int))) return -1;
    int fd;
    memcpy(&fd, CMSG_DATA(header), sizeof(fd));
    // Confirm receipt and wait for the host to drop its copy.
    byte = 1;
    if (send(channel, &byte, 1, MSG_NOSIGNAL) != 1 || recv(channel, &byte, 1, 0) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static napi_value claim(napi_env env, napi_callback_info info) {
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    size_t count = 1;
    napi_value path, result;
    if (napi_get_cb_info(env, info, &count, &path, NULL, NULL) || count != 1 ||
        napi_get_value_string_utf8(env, path, address.sun_path, sizeof(address.sun_path), NULL))
        return NULL;
    int fd = -1;
    int channel = socket(AF_UNIX, SOCK_STREAM, 0);
    if (channel >= 0) {
        if (!connect(channel, (struct sockaddr *)&address, sizeof(address)))
            fd = receive_fd(channel);
        close(channel);
    }
    if (napi_create_int32(env, fd, &result)) {
        if (fd >= 0) close(fd);
        return NULL;
    }
    return result;
}

napi_value napi_register_module_v1(napi_env env, napi_value exports) {
    napi_value function;
    (void)exports;
    if (napi_create_function(env, "claim", 5, claim, NULL, &function)) return NULL;
    return function;
}
