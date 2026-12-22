/*
 * Own-process UDP trace for the explicit RAOP fuzzing example.
 *
 * Build: cc -shared -fPIC -O2 -Wall -Wextra -o raop_udp_trace.so raop_udp_trace.c -ldl -pthread
 * Use only with your own unprivileged test process via LD_PRELOAD, never as a
 * system-wide loader. RAOP_TRACE_TARGET (IPv4) and RAOP_TRACE_OUTPUT (private,
 * O_EXCL file) MUST BOTH be set. Only data-gram peers equal to that target are
 * logged. Payloads are not retained: only the first 12 bytes of the public
 * RTP/RTCP header, packet length, local/peer UDP ports, and syscall result.
 * The original socket call and its return value are preserved.
 */

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

static pthread_once_t initialized = PTHREAD_ONCE_INIT;
static struct in_addr target_ip;
static int trace_fd = -1;
static int include_clock_packets = 0;
static __thread int in_capture;

typedef ssize_t (*send_fn_t)(int, const void *, size_t, int);
typedef ssize_t (*sendto_fn_t)(int, const void *, size_t, int,
                               const struct sockaddr *, socklen_t);
typedef ssize_t (*sendmsg_fn_t)(int, const struct msghdr *, int);
typedef ssize_t (*recv_fn_t)(int, void *, size_t, int);
typedef ssize_t (*recvfrom_fn_t)(int, void *, size_t, int,
                                 struct sockaddr *, socklen_t *);
typedef ssize_t (*recvmsg_fn_t)(int, struct msghdr *, int);

static send_fn_t real_send;
static sendto_fn_t real_sendto;
static sendmsg_fn_t real_sendmsg;
static recv_fn_t real_recv;
static recvfrom_fn_t real_recvfrom;
static recvmsg_fn_t real_recvmsg;

static void initialize(void)
{
    real_send = (send_fn_t)dlsym(RTLD_NEXT, "send");
    real_sendto = (sendto_fn_t)dlsym(RTLD_NEXT, "sendto");
    real_sendmsg = (sendmsg_fn_t)dlsym(RTLD_NEXT, "sendmsg");
    real_recv = (recv_fn_t)dlsym(RTLD_NEXT, "recv");
    real_recvfrom = (recvfrom_fn_t)dlsym(RTLD_NEXT, "recvfrom");
    real_recvmsg = (recvmsg_fn_t)dlsym(RTLD_NEXT, "recvmsg");
    const char *target = getenv("RAOP_TRACE_TARGET");
    const char *path = getenv("RAOP_TRACE_OUTPUT");
    if (target == NULL || path == NULL || target[0] == '\0' || path[0] == '\0') {
        errno = 0;
        return;
    }
    if (inet_pton(AF_INET, target, &target_ip) != 1)
        return;
    trace_fd = open(path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    include_clock_packets = getenv("RAOP_TRACE_CLOCK") != NULL;
    errno = 0;
}

static const struct sockaddr_in *selected_peer(int fd, const struct sockaddr *address)
{
    static __thread struct sockaddr_storage connected;
    const struct sockaddr_in *ipv4 = (const struct sockaddr_in *)address;
    if (address != NULL && address->sa_family == AF_INET && ipv4->sin_addr.s_addr == target_ip.s_addr)
        return ipv4;
    if (address != NULL)
        return NULL;
    socklen_t length = sizeof(connected);
    if (getpeername(fd, (struct sockaddr *)&connected, &length) != 0)
        return NULL;
    const struct sockaddr_in *peer = (const struct sockaddr_in *)&connected;
    if (connected.ss_family == AF_INET && peer->sin_addr.s_addr == target_ip.s_addr)
        return peer;
    return NULL;
}

static void header_from_iov(const struct iovec *iov, size_t count, size_t wanted,
                            unsigned char *header)
{
    size_t written = 0;
    if (iov == NULL)
        return;
    for (size_t i = 0; i < count && written < wanted; i++) {
        if (iov[i].iov_base == NULL || iov[i].iov_len == 0)
            continue;
        size_t bytes = iov[i].iov_len < wanted - written ? iov[i].iov_len : wanted - written;
        memcpy(header + written, iov[i].iov_base, bytes);
        written += bytes;
    }
}

static void trace_packet(int fd, const char *direction,
                         const struct sockaddr *peer_candidate,
                         const struct iovec *iov, size_t iov_count, ssize_t result,
                         int call_errno)
{
    if (in_capture || trace_fd < 0)
        return;
    int type = 0;
    socklen_t type_length = sizeof(type);
    if (getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &type_length) != 0 || type != SOCK_DGRAM)
        return;
    const struct sockaddr_in *peer = selected_peer(fd, peer_candidate);
    if (peer == NULL)
        return;
    if (result < 0 && (call_errno == EAGAIN || call_errno == EWOULDBLOCK))
        return;

    struct sockaddr_storage local;
    socklen_t local_length = sizeof(local);
    unsigned short local_port = 0;
    if (getsockname(fd, (struct sockaddr *)&local, &local_length) == 0 &&
        local.ss_family == AF_INET)
        local_port = ntohs(((const struct sockaddr_in *)&local)->sin_port);

    unsigned char header[32] = {0};
    size_t wanted = result > 0 && (size_t)result < sizeof(header) ? (size_t)result : sizeof(header);
    if (wanted > 12)
        wanted = 12;
    header_from_iov(result > 0 ? iov : NULL, iov_count, wanted, header);
    if (include_clock_packets && result >= 32 && header[0] == 0x80 &&
        (header[1] == 0xd2 || header[1] == 0xd3)) {
        wanted = 32;
        header_from_iov(iov, iov_count, wanted, header);
    }
    char hex[sizeof(header) * 2 + 1] = {0};
    for (size_t i = 0; i < wanted; i++)
        (void)snprintf(hex + i * 2, 3, "%02x", header[i]);

    struct timespec now = {0};
    (void)clock_gettime(CLOCK_MONOTONIC, &now);
    in_capture = 1;
    char line[640];
    int length = snprintf(
        line, sizeof(line),
        "{\"time_s\":%lld.%09ld,\"direction\":\"%s\",\"local_port\":%u,\"peer_port\":%u,"
        "\"length\":%lld,\"errno\":%d,\"header_hex\":\"%s\"}\n",
        (long long)now.tv_sec, now.tv_nsec, direction, local_port, ntohs(peer->sin_port),
        (long long)result, result < 0 ? call_errno : 0, hex);
    if (length > 0)
        (void)syscall(SYS_write, trace_fd, line,
                      (size_t)length < sizeof(line) ? (size_t)length : sizeof(line) - 1);
    in_capture = 0;
}

static int process_args(int fd, const void *buffer, size_t length,
                        const struct sockaddr *peer, ssize_t result, int call_errno,
                        const char *direction)
{
    struct iovec iov = { .iov_base = (void *)buffer, .iov_len = length };
    trace_packet(fd, direction, peer, &iov, 1, result, call_errno);
    return result >= 0;
}

ssize_t send(int fd, const void *buffer, size_t length, int flags)
{
    pthread_once(&initialized, initialize);
    if (real_send == NULL) {
        errno = ENOSYS;
        return -1;
    }
    ssize_t result = real_send(fd, buffer, length, flags);
    int saved = errno;
    (void)process_args(fd, buffer, length, NULL, result, saved, "tx");
    errno = saved;
    return result;
}

ssize_t sendto(int fd, const void *buffer, size_t length, int flags,
               const struct sockaddr *address, socklen_t address_length)
{
    pthread_once(&initialized, initialize);
    if (real_sendto == NULL) {
        errno = ENOSYS;
        return -1;
    }
    ssize_t result = real_sendto(fd, buffer, length, flags, address, address_length);
    int saved = errno;
    (void)process_args(fd, buffer, length, address, result, saved, "tx");
    errno = saved;
    return result;
}

ssize_t sendmsg(int fd, const struct msghdr *message, int flags)
{
    pthread_once(&initialized, initialize);
    if (real_sendmsg == NULL) {
        errno = ENOSYS;
        return -1;
    }
    ssize_t result = real_sendmsg(fd, message, flags);
    int saved = errno;
    trace_packet(fd, "tx", NULL, message->msg_iov, message->msg_iovlen, result, saved);
    errno = saved;
    return result;
}

ssize_t recv(int fd, void *buffer, size_t length, int flags)
{
    pthread_once(&initialized, initialize);
    if (real_recv == NULL) {
        errno = ENOSYS;
        return -1;
    }
    ssize_t result = real_recv(fd, buffer, length, flags);
    int saved = errno;
    (void)process_args(fd, buffer, length, NULL, result, saved, "rx");
    errno = saved;
    return result;
}

ssize_t recvfrom(int fd, void *buffer, size_t length, int flags,
                 struct sockaddr *address, socklen_t *address_length)
{
    pthread_once(&initialized, initialize);
    if (real_recvfrom == NULL) {
        errno = ENOSYS;
        return -1;
    }
    ssize_t result = real_recvfrom(fd, buffer, length, flags, address, address_length);
    int saved = errno;
    (void)process_args(fd, buffer, length,
                       address_length != NULL && *address_length > 0 ? address : NULL,
                       result, saved, "rx");
    errno = saved;
    return result;
}

ssize_t recvmsg(int fd, struct msghdr *message, int flags)
{
    pthread_once(&initialized, initialize);
    if (real_recvmsg == NULL) {
        errno = ENOSYS;
        return -1;
    }
    ssize_t result = real_recvmsg(fd, message, flags);
    int saved = errno;
    trace_packet(fd, "rx", message->msg_name, message->msg_iov, message->msg_iovlen,
                 result, saved);
    errno = saved;
    return result;
}
