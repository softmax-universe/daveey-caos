/* C interface of CAOSIroh.xcframework (ios/caos-iroh-ffi).
 *
 * Hand-written to match src/lib.rs; build-xcframework.sh checks that every
 * `#[no_mangle]` function in the Rust source is declared here.
 *
 * Ownership:
 *   - every caos_iroh_*_new / caos_iroh_client_connect has one matching *_free;
 *   - strings returned through `error_out` are freed with caos_iroh_string_free;
 *   - a CaosIrohResponse is freed with caos_iroh_response_free;
 *   - a cancel token is PER REQUEST: cancel() aborts only the request holding it
 *     (the other streams on the connection are untouched); free() does not
 *     cancel; a cancelled token stays cancelled.
 * Threading: every function may be called from any thread. A client must not be
 * freed while a request is in flight on it.
 */
#ifndef CAOS_IROH_H
#define CAOS_IROH_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define CAOS_IROH_OK 0
#define CAOS_IROH_BAD_ARGUMENT 1
#define CAOS_IROH_BAD_TICKET 2
#define CAOS_IROH_CONNECT_FAILED 3
#define CAOS_IROH_REQUEST_FAILED 4
#define CAOS_IROH_CANCELLED 5
#define CAOS_IROH_TIMEOUT 6
#define CAOS_IROH_PANIC 7

typedef struct CaosIrohClient CaosIrohClient;
typedef struct CaosIrohCancelToken CaosIrohCancelToken;

typedef struct CaosIrohResponse {
    uint16_t status;
    char *reason;
    uint8_t *body;
    size_t body_len;
} CaosIrohResponse;

/* Library version, static; do not free. */
const char *caos_iroh_version(void);

CaosIrohCancelToken *caos_iroh_cancel_token_new(void);
void caos_iroh_cancel_token_cancel(const CaosIrohCancelToken *token);
void caos_iroh_cancel_token_free(CaosIrohCancelToken *token);

/* Connect to a caos://<ticket> server. Blocks until connected, cancelled or
 * timeout_ms passes (0 = no limit). Returns NULL on failure with a CAOS_IROH_*
 * code in *status_out and a message in *error_out. `cancel`, `status_out` and
 * `error_out` may be NULL. */
CaosIrohClient *caos_iroh_client_connect(const char *url,
                                         uint64_t timeout_ms,
                                         const CaosIrohCancelToken *cancel,
                                         int *status_out,
                                         char **error_out);
void caos_iroh_client_free(CaosIrohClient *client);

/* One HTTP/1.1 request on its own stream; blocks for the whole response.
 * Returns CAOS_IROH_OK and sets *response_out for ANY HTTP response (even 404);
 * otherwise a CAOS_IROH_* code and, if error_out is non-NULL, a message.
 * header_names / header_values are header_count parallel C strings (may be NULL
 * when header_count is 0). body may be NULL when body_len is 0. timeout_ms
 * bounds the whole exchange (0 = no limit). `cancel` may be NULL. */
int caos_iroh_request(const CaosIrohClient *client,
                      const char *method,
                      const char *path,
                      const char *const *header_names,
                      const char *const *header_values,
                      size_t header_count,
                      const uint8_t *body,
                      size_t body_len,
                      uint64_t timeout_ms,
                      const CaosIrohCancelToken *cancel,
                      CaosIrohResponse **response_out,
                      char **error_out);

void caos_iroh_response_free(CaosIrohResponse *response);
void caos_iroh_string_free(char *string);

#ifdef __cplusplus
}
#endif

#endif /* CAOS_IROH_H */
