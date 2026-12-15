#!/bin/sh
# A stand-in for CHARLIEBOT_TEST_CHROME_BIN whose DevTools calls never answer. It writes one line to stderr, records its
# pid in STALL_PID_FILE and sleeps. The driver's pipes (descriptors 3 and 4) stay open and unread, as a stalled browser's do.
echo "never-answers browser: started, no DevTools reply" >&2
echo "$$" > "$STALL_PID_FILE"
exec sleep 300
