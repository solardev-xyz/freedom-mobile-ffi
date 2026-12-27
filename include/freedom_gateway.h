/*
 * A request to a gateway that a contract named (EIP-3668, CCIP-Read): the
 * host's half of freedom-core's `shell.gateway` (its docs/design/0004).
 *
 * A contract can name any host, one of the user's own network among them. So
 * every address is judged where the connection is made, by the same table that
 * freedom-ipfs uses, and nothing is sent to one that isn't public.
 */
#ifndef FREEDOM_GATEWAY_H
#define FREEDOM_GATEWAY_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* What `done` gets in place of a status. */
#define FREEDOM_GATEWAY_NETWORK (-1)   /* no answer: DNS, connection, TLS */
#define FREEDOM_GATEWAY_REFUSED (-2)   /* not https to a public host by name */
#define FREEDOM_GATEWAY_TOO_LARGE (-3) /* the answer is over `limit` */
#define FREEDOM_GATEWAY_CANCELLED (-4)

/*
 * A GET, or with a `body` a POST of that JSON. Returns the request's number;
 * 0 is an argument that is null, and `done` isn't called then.
 *
 * `done` is called once, possibly before this returns, from the library's own
 * thread (from the caller's where the system has none left, with
 * FREEDOM_GATEWAY_NETWORK):
 * with the HTTP status and, for 2xx, the body, which is valid for that call
 * only. No redirect is followed. There is no timeout: cancel it.
 *
 * All answers come from one thread. `done` returns soon, and doesn't wait for
 * another request's answer: that one comes after it has returned.
 */
uint64_t freedom_gateway_fetch(const char *url, const uint8_t *body, size_t length,
                               size_t limit, void *context,
                               void (*done)(void *context, int32_t status,
                                            const uint8_t *body, size_t length));

/* Ends the request, if it still runs, as FREEDOM_GATEWAY_CANCELLED. */
void freedom_gateway_cancel(uint64_t request);

#ifdef __cplusplus
}
#endif

#endif /* FREEDOM_GATEWAY_H */
