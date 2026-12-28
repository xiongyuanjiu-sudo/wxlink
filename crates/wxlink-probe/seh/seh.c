/* SEH protection layer.
 *
 * Rust has no __try/__except, but calling WeChat internals can fault.
 * This wrapper catches hardware exceptions so a bad call does not kill the process.
 *
 * Only wxlink_seh_run lives here. The old wxlink_safe_read / wxlink_safe_write
 * helpers were moved to Rust (ReadProcessMemory / WriteProcessMemory on self,
 * which fail on bad addresses instead of raising exceptions).
 *
 * NOTE: keep this file pure ASCII. MSVC on a GBK codepage (936) mangles
 * non-ASCII bytes in comments and produces bogus syntax errors.
 */

#include <windows.h>

typedef void (*seh_callback_t)(void* ctx);

/* Returns 0 on success, otherwise the ExceptionCode. */
/* Statically linked into callers; do NOT dllexport into the PE export table. */
unsigned int wxlink_seh_run(seh_callback_t cb, void* ctx)
{
    __try {
        cb(ctx);
        return 0;
    }
    __except (EXCEPTION_EXECUTE_HANDLER) {
        return GetExceptionCode();
    }
}
