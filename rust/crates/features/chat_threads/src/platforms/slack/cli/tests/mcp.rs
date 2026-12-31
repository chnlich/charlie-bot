//! The user token at Slack's MCP server: `slack request` lists its tools and calls none.

use super::*;

fn mcp_call(url: &str, body: &str) -> RequestCommand {
  let mut command = arguments(url, "user");
  command.request.method = "POST".to_string();
  command.request.json = Some(body.to_string());
  command
}

#[test]
fn the_tool_listing_of_the_mcp_server_reaches_the_send_step_and_a_call_does_not() {
  for method in ["initialize", "notifications/initialized", "tools/list"] {
    let body = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}"}}"#);
    let request =
      mcp_call(token::MCP_URL, &body).request.prepare(Hosts::https(&token::HOSTS)).unwrap();
    assert!(token::admit_mcp("POST", request).is_ok(), "{method}");
  }
  let home = credentials_home(TABLE);
  for body in [
    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slack_send_message"}}"#,
    r#"[{"jsonrpc":"2.0","id":1,"method":"tools/list"}]"#,
    r#"{"jsonrpc":"2.0","id":1}"#,
    r#"{"method":"tools/list"}"#,
    r#"{"jsonrpc":"2.0","method":"tools/list","params":false}"#,
    "tools/list",
  ] {
    // The real URL is safe here: a request that the refusal let through would fail this test on its error text.
    let command = mcp_call(token::MCP_URL, body);
    let hosts = Hosts::https(&token::HOSTS);
    let error = run_request_at(home.path(), &command, false, hosts).unwrap_err();
    assert!(error_text(&error).contains("read-only"), "{body}");
    assert_no_token(&error_text(&error));
  }
  let (url, address, receiver, server) = no_call_stub();
  let listing = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
  let command = mcp_call(&format!("{url}/mcp"), listing);
  let error = run_request_at(home.path(), &command, false, Hosts::loopback()).unwrap_err();
  assert!(error_text(&error).contains("may not call mcp"));
  assert_no_request(address, receiver, server);
}

#[test]
fn a_repeated_key_is_sent_as_the_one_value_that_was_admitted() {
  let body = r#"{"jsonrpc":"2.0","method":"tools/call","method":"tools/list"}"#;
  let request =
    mcp_call(token::MCP_URL, body).request.prepare(Hosts::https(&token::HOSTS)).unwrap();
  let admitted = token::admit_mcp("POST", request).unwrap();
  assert_eq!(admitted.body_bytes().unwrap(), br#"{"jsonrpc":"2.0","method":"tools/list"}"#);
}
