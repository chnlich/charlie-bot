#!/bin/bash
# A stand-in for CHARLIEBOT_TEST_CHROME_BIN whose launch call answers late: Browser.getVersion gets its reply after
# LAUNCH_DELAY_S seconds, as a cold browser's first answer may. It reads the driver's frames from descriptor 3 and
# writes its replies to descriptor 4, as Chrome does, and it answers no other DevTools call. It writes one line to
# stderr, records its pid in STALL_PID_FILE and then reads frames until the driver closes the pipe.
LAUNCH_DELAY_S=16
echo "late-launch browser: started, answers Browser.getVersion after ${LAUNCH_DELAY_S} s" >&2
echo "$$" > "$STALL_PID_FILE"
while IFS= read -r -d '' message <&3; do
  case "$message" in
    *'"method":"Browser.getVersion"'*)
      id=${message#*'"id":'}
      id=${id%%,*}
      sleep "$LAUNCH_DELAY_S"
      printf '{"id":%s,"result":{"product":"stub"}}\0' "$id" >&4 ;;
  esac
done
