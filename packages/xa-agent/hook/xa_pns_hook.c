/* LX06: tap synchronized microphone and hardware playback reference before
 * firmware processing. A fixed microphone keeps the acoustic path stable. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

typedef int (*recorder_fn)(void *, void *, int);
static recorder_fn recorder;
static int fd = -1;
static const struct sockaddr_un addr = {
    .sun_family = AF_UNIX, .sun_path = "/tmp/xa-agent/aec_pcm.sock"
};

__attribute__((constructor)) static void initialize(void) {
    unsetenv("LD_PRELOAD");
    recorder = (recorder_fn)dlsym(RTLD_NEXT, "xaudio_wrapper_recorder_read_ex");
    fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
}

int xaudio_wrapper_recorder_read_ex(void *ctx, void *buf, int len) {
    if (!recorder)
        recorder = (recorder_fn)dlsym(RTLD_NEXT, "xaudio_wrapper_recorder_read_ex");
    int ret = recorder ? recorder(ctx, buf, len) : -1;
    /* Seven 8 ms S16_LE planes: six microphones, then loopback. */
    enum { PLANE = 128 * sizeof(int16_t) };
    if (fd >= 0 && buf && ret == 7 * PLANE) {
        const uint8_t *mic5 = (const uint8_t *)buf + 5 * PLANE;
        (void)sendto(fd, mic5, 2 * PLANE, MSG_DONTWAIT,
                     (const struct sockaddr *)&addr, sizeof(addr));
    }
    return ret;
}
