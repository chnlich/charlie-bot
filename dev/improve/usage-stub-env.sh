# The usage stub's switch for a mock-home read: ENABLE_USAGE_STUB. The server reads its Claude usage through two HTTPS
# hosts, and this switch decides which proxy and trust roots it gets.
#
#   ENABLE_USAGE_STUB=1 (or true) usage_stub_start runs dev/improve/usage-stub.mjs, sets HTTPS_PROXY to the stub and
#                                   SSL_CERT_FILE to the stub's test CA. The stub answers the usage endpoint and refuses
#                                   the token endpoint, and it forwards nothing.
#   ENABLE_USAGE_STUB=0 (or false) The default. HTTPS_PROXY points at a loopback port that nothing listens on, so the
#                                   server's usage request is refused on loopback and reaches no host.
#
# Sourced, not run. usage_stub_start <evidence dir> writes the stub's files into that directory: usage-stub.log,
# usage-stub.out, usage-stub.err and ca/. usage_stub_stop stops a stub that usage_stub_start started.

USAGE_STUB_HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
USAGE_STUB_PID=

# usage_stub_switch: print 1 when the stub is on, 0 when it is off. The default is 0. Any other value refuses.
usage_stub_switch() {
  local value=${ENABLE_USAGE_STUB:-0}
  case $value in
    0 | false) echo 0 ;;
    1 | true) echo 1 ;;
    * )
      echo "ENABLE_USAGE_STUB takes 0, false, 1 or true, not: $value" >&2
      return 2
      ;;
  esac
}

# usage_stub_wait_port <evidence dir>: print the port that the stub announced, once it listens. A stub that exits first
# or does not listen within 30 seconds fails with its error output.
usage_stub_wait_port() {
  local dir=$1 line
  for _ in $(seq 1 300); do
    line=$(grep -m1 '^LISTENING ' "$dir/usage-stub.out" 2>/dev/null || true)
    if [[ -n $line ]]; then
      echo "${line#LISTENING }"
      return 0
    fi
    if ! kill -0 "$USAGE_STUB_PID" 2>/dev/null; then
      echo "usage stub exited before it listened: $(cat "$dir/usage-stub.err")" >&2
      return 1
    fi
    sleep 0.1
  done
  echo "usage stub did not listen within 30 seconds: $(cat "$dir/usage-stub.err")" >&2
  return 1
}

# usage_stub_start <evidence dir>: set HTTPS_PROXY, and SSL_CERT_FILE when the switch is on, for the server processes
# that start after this call.
usage_stub_start() {
  local dir=$1 state port
  state=$(usage_stub_switch) || return 2
  if [[ $state == 0 ]]; then
    # The port of a listener that has just closed: nothing listens on it when the server starts.
    port=$(node -e '
      const net = require("node:net");
      const server = net.createServer();
      server.listen(0, "127.0.0.1", () => { console.log(server.address().port); server.close(); });
    ') || {
      echo "usage_stub_start: no free loopback port for the closed proxy" >&2
      return 1
    }
  else
    mkdir -p "$dir/ca" || return 1
    node "$USAGE_STUB_HERE/usage-stub.mjs" --log "$dir/usage-stub.log" --ca-dir "$dir/ca" \
      >"$dir/usage-stub.out" 2>"$dir/usage-stub.err" &
    USAGE_STUB_PID=$!
    port=$(usage_stub_wait_port "$dir") || return 1
    export SSL_CERT_FILE="$dir/ca/ca.pem"
  fi
  export HTTPS_PROXY="http://127.0.0.1:$port"
}

# usage_stub_stop: stop the stub that usage_stub_start started, if any, and wait for it to exit.
usage_stub_stop() {
  if [[ -n $USAGE_STUB_PID ]]; then
    if kill -0 "$USAGE_STUB_PID" 2>/dev/null; then
      kill -TERM "$USAGE_STUB_PID"
    fi
    wait "$USAGE_STUB_PID" 2>/dev/null || true
    USAGE_STUB_PID=
  fi
}
