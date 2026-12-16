/*
 * Links a C program against the static library through the header, as the
 * iOS and Android shells do: a wrong signature or a missing symbol fails
 * here, not on a phone. Run by scripts/ffi-smoke.sh.
 */
#include <stdio.h>
#include <string.h>

#include "tresse.h"

static void on_write(void *ctx, const uint8_t *const *packets,
                     const size_t *lens, size_t count) {
    (void)ctx;
    (void)packets;
    (void)lens;
    (void)count;
}

int main(void) {
    char err[128] = {0};
    char status[512] = {0};

    if (strlen(tresse_version()) == 0) {
        return 1;
    }
    if (tresse_start("not a configuration", on_write, NULL, err, sizeof err) != NULL
        || strlen(err) == 0) {
        return 2;
    }
    /* Keys are placeholders: the tunnel starts and stays "connecting". */
    tresse_tunnel *t = tresse_start(
        "private_key = \"0101010101010101010101010101010101010101010101010101010101010101\"\n"
        "pop_public_key = \"0202020202020202020202020202020202020202020202020202020202020202\"\n"
        "[tun]\naddress = \"10.77.0.2\"\nprefix = 24\n"
        "[[path]]\nid = 0\npop = \"127.0.0.1:9\"\n",
        on_write, NULL, err, sizeof err);
    if (t == NULL) {
        fprintf(stderr, "start: %s\n", err);
        return 3;
    }
    uint8_t packet[40] = {0x45};
    tresse_packet_in(t, packet, sizeof packet);
    if (!tresse_path_up(t, "id = 1\npop = \"127.0.0.1:9\"")) {
        return 4;
    }
    tresse_path_down(t, 1);
    tresse_interface_changed(t, "nothing0", true);
    if (tresse_config_json("[tun]", status, sizeof status) != 0) {
        return 6;
    }
    size_t n = tresse_status(t, status, sizeof status);
    if (n == 0 || strstr(status, "\"state\":\"connecting\"") == NULL) {
        fprintf(stderr, "status: %s\n", status);
        return 5;
    }
    uint8_t records[64];
    uint64_t lost = 0;
    tresse_trace(t, 0xFFFFFFFFu);
    if (tresse_trace_drain(t, records, sizeof records, &lost) % 16 != 0) {
        return 7;
    }
    tresse_stop(t);
    printf("tresse %s: C interface ok\n", tresse_version());
    return 0;
}
