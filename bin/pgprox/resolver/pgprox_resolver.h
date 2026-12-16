#ifndef PGPROX_RESOLVER_H
#define PGPROX_RESOLVER_H

#include <stdint.h>

/* v1 uses UTF-8 JSON. The three payloads match the WIT provider records
 * with snake_case field names. The refresh credential reply is a JSON string.
 * Return 0 for success, 1 for rejected token, 2 for expired token,
 * 3 for permission denied, and 4 for temporary unavailability.
 * Both buffers belong to the caller and are valid only for this call.
 * On success set *written to the number of output bytes, without a NUL.
 * Never write past capacity. Callbacks must be thread-safe and must not unwind.
 * The resolve response may include "shadow" with "transaction_sampling"
 * (boolean) and optional "destination" (same fields as "primary").
 * It may include "placement" with "replica_source" ("Unspecified",
 * "Explicit" or "Discover"), optional "primary_zone" (string) and
 * "replica_zones" (array of string or null, by replica position). ADR 0043.
 */
#define PGPROX_RESOLVE 1u
#define PGPROX_REFRESH_TOPOLOGY 2u
#define PGPROX_REFRESH_CREDENTIAL 3u

uint32_t pgprox_resolver_v1(uint32_t operation, const uint8_t *input,
                            uint32_t input_length, uint8_t *output,
                            uint32_t capacity, uint32_t *written);

#endif
