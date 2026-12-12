#!/usr/bin/env bash
# Tests of the usage stub's switch (dev/improve/usage-stub-env.sh), run for real: the default is 0,
# the off setting points HTTPS_PROXY at a loopback port that refuses connections, and the on setting serves the fixed
# reading through the stub's proxy to curl, which trusts only the stub's test CA.
#
#   dev/improve/usage-stub-env.test.sh
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TMP=$(mktemp -d)
ENV_FILE="$HERE/usage-stub-env.sh"
trap 'usage_stub_stop; rm -rf -- "$TMP"' EXIT

fail() {
  printf 'usage-stub-env test: %s\n' "$*" >&2
  exit 1
}

# shellcheck source=usage-stub-env.sh
source "$ENV_FILE"

# The default is 0: an unset switch takes the off setting.
default=$(env -u ENABLE_USAGE_STUB bash -c 'source "$1"; usage_stub_switch' _ "$ENV_FILE") \
  || fail "the unset switch was refused"
[[ $default == 0 ]] || fail "the default of ENABLE_USAGE_STUB is $default, not 0"

for setting in 1 true; do
  got=$(ENABLE_USAGE_STUB=$setting bash -c 'source "$1"; usage_stub_switch' _ "$ENV_FILE")
  [[ $got == 1 ]] || fail "ENABLE_USAGE_STUB=$setting reads as $got, not 1"
done
for setting in 0 false; do
  got=$(ENABLE_USAGE_STUB=$setting bash -c 'source "$1"; usage_stub_switch' _ "$ENV_FILE")
  [[ $got == 0 ]] || fail "ENABLE_USAGE_STUB=$setting reads as $got, not 0"
done
if ENABLE_USAGE_STUB=yes bash -c 'source "$1"; usage_stub_switch' _ "$ENV_FILE" 2>"$TMP/refusal.err"; then
  fail "ENABLE_USAGE_STUB=yes was accepted"
fi
grep -q 'takes 0, false, 1 or true' "$TMP/refusal.err" || fail "the refusal does not name the accepted values"

# Off: HTTPS_PROXY names a loopback port that nothing listens on, and no stub starts.
ENABLE_USAGE_STUB=0 usage_stub_start "$TMP/off"
[[ -z $USAGE_STUB_PID ]] || fail "the off setting started a stub"
[[ -z ${SSL_CERT_FILE:-} ]] || fail "the off setting set SSL_CERT_FILE"
off_port=${HTTPS_PROXY##*:}
[[ $HTTPS_PROXY == http://127.0.0.1:* ]] || fail "the off proxy is not on loopback: $HTTPS_PROXY"
if (exec 3<>"/dev/tcp/127.0.0.1/$off_port") 2>/dev/null; then
  fail "something listens on the off proxy port $off_port"
fi
unset HTTPS_PROXY

# On: the stub listens on the announced port, its CA is the trust root, and curl gets the fixed reading through it.
ENABLE_USAGE_STUB=1 usage_stub_start "$TMP/on"
[[ -n $USAGE_STUB_PID ]] || fail "the on setting started no stub"
[[ $SSL_CERT_FILE == "$TMP/on/ca/ca.pem" && -s $SSL_CERT_FILE ]] || fail "SSL_CERT_FILE is not the stub's CA"
on_port=${HTTPS_PROXY##*:}
(exec 3<>"/dev/tcp/127.0.0.1/$on_port") 2>/dev/null || fail "the stub does not listen on $on_port"
status=$(curl --silent --show-error --max-time 20 --output "$TMP/usage.json" --write-out '%{http_code}' \
  --proxy "$HTTPS_PROXY" --cacert "$SSL_CERT_FILE" https://api.anthropic.com/api/oauth/usage)
[[ $status == 200 ]] || fail "the usage endpoint answered $status through the stub"
grep -q '"utilization":42' "$TMP/usage.json" || fail "the usage body lacks the fixed reading: $(cat "$TMP/usage.json")"
grep -q ' GET api.anthropic.com /api/oauth/usage 200$' "$TMP/on/usage-stub.log" \
  || fail "the stub log lacks the usage request"
usage_stub_stop
(exec 3<>"/dev/tcp/127.0.0.1/$on_port") 2>/dev/null && fail "the stub still listens after usage_stub_stop"

printf 'usage-stub-env test: PASS\n'
