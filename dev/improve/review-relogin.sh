# What review-run.sh reads to tell that a renewal of the login cut a review off. A renewal revokes the access token a
# running review holds, and review-login.sh then replaces `review/login` of the launch with the new one. A token stays
# in shell variables: nothing here prints it anywhere but to the caller's capture.

# review_auth_failure <events file>: prints the name of the authentication failure the review's own stream ends with,
# and nothing when it ends another way. The last assistant event outside a subagent decides, so an earlier or a
# subagent's failure does not count. The name is built from fixed words and the event's error code, never from its
# free text.
review_auth_failure() {
  [[ -f $1 ]] || return 0
  jq -rnR '[inputs | fromjson? | select(.type? == "assistant" and .parent_tool_use_id == null)] | last
    | select(. != null and .is_api_error_message == true and .error == "authentication_failed"
        and (.api_error_status == null or .api_error_status == 401))
    | ((.api_error | strings | select(test("^[a-z_]{1,40}$"))) // "authentication_failed") as $code
    | "authentication failure: \($code)" + (if .api_error_status == 401 then " (HTTP 401)" else "" end)' "$1"
}

# review_login_current: prints the access token of the launch's review login, and nothing when it holds none.
review_login_current() {
  local login=$IMPROVE_LAUNCH_DIR/review/login
  [[ -f $login ]] || return 0
  sed -n 's/^CLAUDE_CODE_OAUTH_TOKEN=//p' "$login"
}
