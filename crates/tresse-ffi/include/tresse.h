/*
 * tresse C interface: the client tunnel, for the iOS and Android shells.
 *
 * The shell owns the platform tunnel (NEPacketTunnelProvider, VpnService)
 * and its packets; Rust owns everything else: sockets bound per interface,
 * handshake, session, scheduling, repair. Every function may be called from
 * any thread. Strings are NUL-terminated UTF-8.
 *
 * Kept by hand in step with crates/tresse-ffi/src/lib.rs; the CI compiles
 * and runs a C program against it.
 */
#ifndef TRESSE_H
#define TRESSE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct tresse_tunnel tresse_tunnel;

/*
 * Receives the IP packets leaving the tunnel towards the device: `count`
 * of them (1 to 64), packet i being `lens[i]` bytes at `packets[i]`. They
 * are what queued while the previous call ran: write them to the system
 * in one go. Called from a tresse thread, one call at a time; the arrays
 * and the packets are valid for the duration of the call only.
 */
typedef void (*tresse_write_fn)(void *ctx, const uint8_t *const *packets,
                                const size_t *lens, size_t count);

/*
 * Start a tunnel from a client configuration (TOML, as tresse-client
 * reads it).
 * Returns at once: the handshake runs in the background and is retried
 * until tresse_stop. NULL if the configuration is invalid; the reason is
 * then written to `err` (truncated to `err_cap`, NUL-terminated).
 */
tresse_tunnel *tresse_start(const char *config_toml, tresse_write_fn write,
                            void *ctx, char *err, size_t err_cap);

/*
 * Hand one IP packet from the device to the tunnel. False if it was
 * dropped (queue full, or too large).
 */
bool tresse_packet_in(tresse_tunnel *t, const uint8_t *packet, size_t len);

/*
 * Add or replace one path, described as the body of a [[path]] table
 * ("id = 1\npop = \"203.0.113.10:51820\"\ninterface = \"en0\""), for a path
 * the configuration does not hold. False if the description is
 * invalid.
 */
bool tresse_path_up(tresse_tunnel *t, const char *path_toml);

/* Remove a path at once: its interface is gone. */
void tresse_path_down(tresse_tunnel *t, uint8_t path_id);

/*
 * An interface came up or went away ("en0", "pdp_ip0", "wlan0"): the
 * configured paths bound to it are brought up (again: a new socket) or
 * removed. What a shell calls from its network monitor.
 */
void tresse_interface_changed(tresse_tunnel *t, const char *name, bool up);

/*
 * What the shell needs from a configuration to set the platform tunnel
 * up, as JSON, without reading TOML itself. Same buffer convention as
 * tresse_status; 0 if the configuration is invalid.
 *
 * {"address":"10.77.0.2","prefix":24,"address6":"fd77::2","prefix6":64,
 *  "mtu":1380,"dns":["1.1.1.1"],"interfaces":["en0","pdp_ip0"],
 *  "pop":"203.0.113.10"}
 */
size_t tresse_config_json(const char *config_toml, char *buf, size_t cap);

/*
 * Write the tunnel's state as JSON to `buf` (truncated to `cap`,
 * NUL-terminated). Returns the length of the whole document, without the
 * NUL: call again with a larger buffer if it is >= cap.
 *
 * {"state":"connecting|up|failed","session":"0000abcd","error":"...",
 *  "paths":[{"id":0,"state":"Active","srtt_us":21000,"loss_pct":0,
 *            "acked":10,"lost":0,"bandwidth_kbps":4000,"pacing_kbps":4000,
 *            "rttvar_us":900,"queue_us":0,"in_flight":0,
 *            "stripe_window":60000,"mtu":1452}],
 *  "device_rx":0,"device_tx":0,"udp_rx":0,"udp_tx":0,"dropped":0}
 * "clock_skew_ppb" appears beside "session" once measured: how much faster
 * the PoP's clock runs than this device's, parts per billion (ADR 0029).
 * "mtu" is the largest datagram the path is given, found by probing
 * (ADR 0032).
 */
size_t tresse_status(tresse_tunnel *t, char *buf, size_t cap);

/*
 * Record what the session decides and measures (docs/adr/0025-trace.md):
 * `mask` has bit k set for record kind k; 0xFFFFFFFF records everything,
 * 0 stops. Kept across reconnections. Off by default.
 */
void tresse_trace(tresse_tunnel *t, uint32_t mask);

/*
 * Take the trace records kept since the last call, oldest first: 16 bytes
 * each, little-endian (t_us u32, kind u8, path u8, a u16, b u32, c u32).
 * Returns the bytes written to `buf`, a multiple of 16. `*lost` (if not
 * NULL) receives the records lost so far: overwritten before a call, or
 * not fitting in `cap`. tresse keeps up to 4096 records (65536 bytes)
 * between two calls. The records hold no user data; written to a file as
 * they come, they are what tools/wireshark/tresse.lua decodes.
 */
size_t tresse_trace_drain(tresse_tunnel *t, uint8_t *buf, size_t cap, uint64_t *lost);

/* Stop the tunnel and free it. `t` must not be used afterwards. */
void tresse_stop(tresse_tunnel *t);

/* The library's version, a static string. */
const char *tresse_version(void);

#ifdef __cplusplus
}
#endif

#endif /* TRESSE_H */
