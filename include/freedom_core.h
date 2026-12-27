/*
 * freedom-core's engine in the app's process: the wallet's vault, approvals,
 * names, chain data and stores, the code desktop runs as `freedom-cored`.
 *
 * The app takes the place of desktop's main process. It opens an engine,
 * sends `core.hello` as the first frame, and then speaks the same frames:
 * freedom-core's docs/design/0001 (the protocol), 0018 (the engine in an
 * app), and protocol/schema.json (every method).
 *
 * One engine at a time in a process, named by the number `open` gives. No
 * number is ever used twice, and a call with one that is over does nothing.
 */
#ifndef FREEDOM_CORE_H
#define FREEDOM_CORE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* What freedom_core_open and freedom_core_send return. */
#define FREEDOM_CORE_OK 0
#define FREEDOM_CORE_ERR_ARGUMENT 1  /* a null pointer, or a config that isn't one */
#define FREEDOM_CORE_ERR_RUNNING 2   /* this process runs an engine already */
#define FREEDOM_CORE_ERR_DIRECTORY 3 /* a directory isn't absolute and normalized */
#define FREEDOM_CORE_ERR_THREAD 4    /* no thread could be started */
#define FREEDOM_CORE_ERR_ENDED 5     /* that engine has ended, or is ending */
#define FREEDOM_CORE_ERR_SIZE 6      /* no frame holds a payload that long */

/* Why an engine ended. */
#define FREEDOM_CORE_END_CLOSED 0    /* it was asked to */
#define FREEDOM_CORE_END_INTERNAL 1  /* a bug in the engine: open another */
#define FREEDOM_CORE_END_STORAGE 2   /* the profile's storage can't be used */
#define FREEDOM_CORE_END_LOCK_HELD 3 /* something else holds the profile */
#define FREEDOM_CORE_END_PROTOCOL 4  /* a frame the engine can't take: a bug in the app */

/*
 * What the engine calls, from threads of its own, several at once. Each call
 * copies what it needs and returns. It must not wait for a thread that may
 * be in one of the functions below, and must not call freedom_core_send,
 * which can wait.
 */
typedef struct FreedomCoreCallbacks {
    /*
     * One frame, in order. The payload may hold a secret (a recovery phrase
     * the user asked to see), is valid for this call only, and is wiped when
     * it returns.
     */
    void (*frame)(void *context, uint8_t kind, const uint8_t *payload, size_t length);
    /* One log line, a JSON object. Valid for this call only. */
    void (*log)(void *context, const char *line);
    /*
     * The engine has ended (FREEDOM_CORE_END_*). The last call: every other
     * has returned, and `context` can be freed. freedom_core_open can be
     * called from here on, in this call too.
     */
    void (*ended)(void *context, int32_t end);
} FreedomCoreCallbacks;

/*
 * Starts an engine and writes its number to *out_engine. It then waits 10 s
 * for `core.hello`. config_json names the profile's directories, absolute and
 * normalized:
 *
 *   { "identity_dir": "...", "lock_dir": "...", "freedom_root": "...",
 *     "bee_root": "..." | null, "radicle_root": "..." | null }
 *
 * Whoever works on these stores must always name the same identity_dir and
 * lock_dir: the lock that keeps two of them apart depends on both.
 *
 * On FREEDOM_CORE_OK, `ended` is called once, whatever happens, and possibly
 * before this returns. Otherwise nothing is ever called.
 */
int32_t freedom_core_open(const char *config_json, FreedomCoreCallbacks callbacks,
                          void *context, uint64_t *out_engine);

/*
 * Sends one frame, copied. Waits while the engine has a mebibyte unread, so
 * never call it on the main thread. freedom_core_close ends the wait.
 */
int32_t freedom_core_send(uint64_t engine, uint8_t kind, const uint8_t *payload,
                          size_t length);

/*
 * Asks the engine to end, and returns at once. What was sent before is still
 * read. `ended` says when it is over: usually at once, a few seconds later
 * where a write is under way.
 */
void freedom_core_close(uint64_t engine);

/*
 * The key a site's permissions are under, for the page at `url`, the address
 * the app shows it at; to be freed with freedom_core_free_string. Null for a
 * page without one, and for text that isn't UTF-8. It needs no engine, and is
 * quick enough for the main thread.
 */
char *freedom_core_page_key(const char *url);

/*
 * The Swarm and the Radicle node, which run in this process too and start
 * with a key the engine keeps for them (freedom-core's design 0020). The key
 * never leaves this library.
 *
 * All four block: never call them on the main thread. Call those of one node
 * from one serial queue, so that they come in the order they were asked for.
 * A stop waits for a start that is under way. If they come from several
 * threads all the same, a stop also ends each start that was called before it.
 *
 * What they give out is null where there is nothing, also with
 * FREEDOM_CORE_ERR_ARGUMENT.
 */

/* What starting a node comes to, beside FREEDOM_CORE_ERR_ARGUMENT and
 * FREEDOM_CORE_ERR_ENDED. A node runs after the first two only. */
#define FREEDOM_CORE_NODE_WALLET 10       /* it runs, with a key of the engine's: the wallet's, or
                                             Radicle's of the app before the engine */
#define FREEDOM_CORE_NODE_OWN 11          /* it runs, with the identity in its own folder */
#define FREEDOM_CORE_NODE_AFTER_UNLOCK 12 /* the wallet has to be opened once: try again then */
#define FREEDOM_CORE_NODE_STOPPED 13      /* a stop came in between */
#define FREEDOM_CORE_NODE_RUNNING 14      /* one runs already */
#define FREEDOM_CORE_NODE_NOT_READY 15    /* core.hello hasn't been answered yet */
#define FREEDOM_CORE_NODE_UNAVAILABLE 16  /* the Keychain gives nothing out, as while the phone is locked */
#define FREEDOM_CORE_NODE_STORAGE 17      /* the profile can't be read */
#define FREEDOM_CORE_NODE_FAILED 18       /* the node didn't start: see its error */

struct AntHandle;

/*
 * Starts the Swarm node over `folder`. `config_json` is ant_init_with_config's
 * without `identity_json`, or null. With `own` it is the identity in the
 * folder whatever the engine says, and `engine` isn't asked.
 *
 * `setup` is called once with the node, on this thread, before anyone else
 * has it: for what the app sets on it, and its gateway. Where it returns
 * false, the node ends.
 *
 * *out_node is the node, for the other ant_* functions, until
 * freedom_core_stop_swarm is called: from then on it must not be used. Never
 * call ant_shutdown with it. *out_error (may be null) is Ant's message or
 * null, to be freed with freedom_core_free_string.
 */
int32_t freedom_core_start_swarm(uint64_t engine, const char *folder,
                                 const char *config_json, bool own,
                                 bool (*setup)(void *context, struct AntHandle *node),
                                 void *context, struct AntHandle **out_node,
                                 char **out_error);

/* Ends the Swarm node, its gateway first. Nothing of either runs after it. */
void freedom_core_stop_swarm(void);

/*
 * Starts the Radicle node over `home`, for libradicle's other functions; its
 * own start, start_with_key and shutdown aren't to be called beside these.
 * *out_answer (may be null) is libradicle's answer, {"did":"..."} or
 * {"error":"..."}, or null where it wasn't asked; to be freed with
 * freedom_core_free_string.
 */
int32_t freedom_core_start_radicle(uint64_t engine, const char *home, const char *alias,
                                   char **out_answer);

/* Ends the Radicle node. Libradicle's answer, to be freed as above, or null
 * where none runs. */
char *freedom_core_stop_radicle(void);

void freedom_core_free_string(char *string);

#ifdef __cplusplus
}
#endif

#endif /* FREEDOM_CORE_H */
