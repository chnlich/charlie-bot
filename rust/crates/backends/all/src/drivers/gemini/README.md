# charliebot-backends: gemini driver

The `gemini` backend type: the gemini CLI in stream-json mode, and the two legacy credential keys (`gemini_api_key`
and `gemini_model`) that the config migrates to `gemini.api_key` and `gemini.model`.

## Public API

- `charliebot_backends::drivers::gemini::register` and `charliebot_backends::drivers::gemini::register_with_host`, which register the `gemini` type, its
  option schema and its two legacy credential keys
- `charliebot_backends::drivers::gemini::factory::GeminiFactory`
