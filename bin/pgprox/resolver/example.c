/* Synthetic test provider. It accepts exactly the fixture token and
 * illustrates the C boundary with two tenant roles. */
#include "pgprox_resolver.h"
#include <string.h>

static int includes(const uint8_t *input, uint32_t length, const char *needle) {
    size_t width = strlen(needle);
    for (size_t index = 0; index + width <= length; index++) {
        if (memcmp(input + index, needle, width) == 0) return 1;
    }
    return 0;
}

uint32_t pgprox_resolver_v1(uint32_t operation, const uint8_t *input,
                            uint32_t length, uint8_t *output,
                            uint32_t capacity, uint32_t *written) {
    const char *reply;
    if (operation == PGPROX_RESOLVE) {
        if (!includes(input, length, "\"token\":\"eyJhbGciOiJFUzI1NiJ9.e30.signature\"")) return 1;
        if (!includes(input, length, "\"client_address\":\"127.0.0.1\"")) return 1;
        if (includes(input, length, "\"startup_user\":\"writer_a\"")) {
            reply = "{\"tenant\":\"a\",\"primary\":{\"address\":{\"host\":\"old-db\",\"port\":5432},\"database\":\"one\",\"user\":\"writer_a\",\"password\":\"old-a\",\"plaintext\":true},\"replicas\":[],\"ttl_seconds\":5,\"session_pooling\":false}";
        } else if (includes(input, length, "\"startup_user\":\"writer_b\"")) {
            reply = "{\"tenant\":\"b\","
                    "\"primary\":{\"address\":{\"host\":\"old-db\",\"port\":5432},\"database\":\"two\",\"user\":\"writer_b\",\"password\":\"old-b\",\"plaintext\":true},"
                    "\"replicas\":[],\"ttl_seconds\":5,\"session_pooling\":false,"
                    "\"shadow\":{\"transaction_sampling\":true,\"destination\":"
                    "{\"address\":{\"host\":\"new-db\",\"port\":5432},\"database\":\"two\",\"user\":\"writer_b\",\"password\":\"new-b\",\"plaintext\":true}}}";
        } else if (includes(input, length, "\"startup_user\":\"writer_c\"")) {
            reply = "{\"tenant\":\"c\",\"primary\":{\"address\":{\"host\":\"old-db\",\"port\":5432},\"database\":\"three\",\"user\":\"writer_c\",\"password\":\"old-c\",\"plaintext\":true},\"replicas\":[],\"ttl_seconds\":5,\"session_pooling\":false}";
        } else {
            return 3;
        }
    } else if (operation == PGPROX_REFRESH_TOPOLOGY) {
        reply = "{\"host\":\"new-db\",\"port\":5432}";
    } else if (operation == PGPROX_REFRESH_CREDENTIAL) {
        if (includes(input, length, "\"tenant\":\"a\"")) {
            reply = "\"new-a\"";
        } else if (includes(input, length, "\"tenant\":\"b\"")) {
            reply = "\"new-b\"";
        } else if (includes(input, length, "\"tenant\":\"c\"")) {
            reply = "\"new-c\"";
        } else {
            return 3;
        }
    } else {
        return 4;
    }

    size_t size = strlen(reply);
    if (size > capacity) return 4;
    memcpy(output, reply, size);
    *written = (uint32_t)size;
    return 0;
}
