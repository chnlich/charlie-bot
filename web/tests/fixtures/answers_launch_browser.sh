#!/bin/bash
# A stand-in for CHARLIEBOT_TEST_CHROME_BIN that answers Browser.getVersion and no other DevTools call. It reads the
# driver's frames from descriptor 3 and writes its replies to descriptor 4, as Chrome does. It writes one line to
# stderr, records its pid in STALL_PID_FILE and then reads frames until the driver closes the pipe.
echo "launch-only browser: started, answers Browser.getVersion" >&2
echo "$$" > "$STALL_PID_FILE"
while IFS= read -r -d '' message <&3; do
  case "$message" in
    *'"method":"Browser.getVersion"'*)
      id=${message#*'"id":'}
      id=${id%%,*}
      printf '{"id":%s,"result":{"product":"stub"}}\0' "$id" >&4 ;;
  esac
done
