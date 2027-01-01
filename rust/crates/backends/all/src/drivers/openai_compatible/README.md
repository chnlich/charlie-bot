# charliebot-backends: openai_compatible driver

The `cc-openai-compatible` backend type and the Anthropic proxy route its calls go through.
The Claude CLI runs every call, so the type's usage counts under Claude Code.

Claude Code reaches the endpoint through the proxy route, which translates the requests and answers
([anthropic_proxy.rs](anthropic_proxy.rs), [translate.rs](translate.rs)).
