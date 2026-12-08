/* C ABI for the embedded Infinity engine (`crates/embedded-ffi`).
 *
 * The engine runs inside the host process: a start entry point opens a data
 * directory and serves the ordinary Thrift front end on an endpoint owned by
 * that directory (a unix socket) or on a loopback port, and the matching stop
 * closes both. A host then talks to it with the existing Thrift client, so
 * there is no second query path to keep in step with the server.
 *
 * Every entry point catches panics: a Rust panic must never unwind across this
 * boundary.
 *
 * Building:
 *   cargo build --release -p embedded-ffi
 *   target/release/libinfinity_embedded.a    (static, what a Go binary links)
 *   target/release/libinfinity_embedded.so   (shared, dlopen or link)
 *
 * The archive carries RocksDB and the storage client's native trust-store code.
 * Link with `pkg-config --libs infinity-embedded`, or pass:
 *   -lstdc++ -lm -lpthread -ldl   (Linux)
 *   -lc++ -lm -lpthread -liconv -framework Security -framework CoreFoundation (macOS)
 *
 * ABI version: INF_EMBEDDED_ABI_VERSION below. Check it at startup.
 */

#ifndef INFINITY_EMBEDDED_H
#define INFINITY_EMBEDDED_H

#ifdef __cplusplus
extern "C" {
#endif

/* 1 for this revision. Bumped whenever a signature or an ownership rule
 * changes. */
#define INF_EMBEDDED_ABI_VERSION 1u

/* Opaque handle to a running engine. */
typedef void *InfEmbeddedHandle;

/*
 * Opens `data_dir` and serves Thrift on a unix socket at `socket_path`.
 *
 * The socket file exists when this returns, so a caller may connect
 * immediately. Returns a handle, or NULL with `*err` set to a malloc'd message
 * (release it with inf_embedded_free). `err` may be NULL if the caller only
 * wants the return code.
 *
 * Not available on Windows, which has no usable unix socket; use
 * inf_embedded_start_tcp there.
 *
 * Either entry point may be used, and a host should prefer the TCP one when it
 * has to run on every platform: a loopback port also avoids the 104-byte
 * `sun_path` limit on macOS.
 */
InfEmbeddedHandle inf_embedded_start(const char *data_dir, const char *socket_path, char **err);

/*
 * Opens `data_dir` and serves Thrift on a loopback port chosen by the OS.
 *
 * `host` may be NULL or empty, which means 127.0.0.1. The assigned port is
 * reported by inf_embedded_addr as "host:port". Same return and ownership
 * rules as inf_embedded_start.
 */
InfEmbeddedHandle inf_embedded_start_tcp(const char *data_dir, const char *host, char **err);

/*
 * Stops the engine and waits for the serving thread, which flushes, dumps the
 * index tails and cleans the log before it exits. The data directory is safe
 * to reopen once this returns.
 *
 * Returns 0. A NULL handle is a no-op, so a caller may stop from a destructor
 * without tracking whether start succeeded. The handle is not usable
 * afterwards.
 */
int inf_embedded_stop(InfEmbeddedHandle handle);

/*
 * The endpoint this handle serves, borrowed from the handle: the socket path or
 * "host:port" matching the entry point that created it. Valid until the handle
 * is stopped. Do not free it.
 */
const char *inf_embedded_addr(const InfEmbeddedHandle handle);

/*
 * Releases a string this library returned. Passing NULL is a no-op.
 *
 * Only strings documented as malloc'd take this; inf_embedded_addr's value is
 * borrowed and must not be passed here.
 */
void inf_embedded_free(char *s);

#ifdef __cplusplus
}
#endif

#endif /* INFINITY_EMBEDDED_H */
