// moonlight-common-c's log callback is C-variadic, which stable Rust cannot
// define: format here and hand Rust a finished line.
#include <stdarg.h>
#include <stdio.h>

extern void rexdesk_log(const char *line);

void rexdesk_log_shim(const char *fmt, ...) {
    char buf[1024];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    rexdesk_log(buf);
}
