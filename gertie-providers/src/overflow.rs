//! Recognizing a request too big for the model's context window (#67).
//!
//! Servers say it in their own words. Structured codes come first
//! (OpenAI's `context_length_exceeded`, llama.cpp's
//! `exceed_context_size_error`); after those, a few narrow phrases each
//! known server uses. Anything else, including every other 400, is not
//! an overflow: a false match would compact a history for no reason.

/// The phrases, lowercased, that only an overflow uses.
const PHRASES: [&str; 6] = [
    // OpenAI (older models), vLLM, OpenRouter, Together, Groq, Mistral.
    "maximum context length",
    // Anthropic: "prompt is too long: 208437 tokens > 200000 maximum".
    "prompt is too long",
    // llama.cpp server.
    "exceeds the available context size",
    // OpenAI (newer models): "Input tokens exceed the configured limit".
    "input tokens exceed the configured limit",
    // Ollama.
    "exceeds the context length",
    // Some relays echo the code in the message.
    "context_length_exceeded",
];

/// Whether an error body (or an in-stream error's JSON) says the request
/// was too big, and the window it names when it names one. The message
/// comes back for the person reading the chat.
pub(crate) fn detect(body: &str) -> Option<(String, Option<u64>)> {
    let value: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let error = value
        .as_ref()
        .map(|value| value.get("error").unwrap_or(value));
    let field = |key: &str| {
        error
            .and_then(|error| error.get(key))
            .and_then(|value| value.as_str())
            .unwrap_or("")
    };
    let message = match field("message") {
        "" => body.trim(),
        message => message,
    };
    let coded =
        field("code") == "context_length_exceeded" || field("type") == "exceed_context_size_error";
    let lowered = message.to_lowercase();
    if !coded && !PHRASES.iter().any(|phrase| lowered.contains(phrase)) {
        return None;
    }
    // llama.cpp names the window as a field.
    let n_ctx = error
        .and_then(|error| error.get("n_ctx"))
        .and_then(|value| value.as_u64());
    Some((
        gertie_core::text::prefix_chars(message, 300).to_string(),
        n_ctx.or_else(|| limit_in(&lowered)),
    ))
}

/// The window a message names: "maximum context length is 8192",
/// "> 200000 maximum", "configured limit of 272000".
fn limit_in(message: &str) -> Option<u64> {
    let number_after = |marker: &str| {
        let at = message.find(marker)? + marker.len();
        let digits: String = message[at..]
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == ',')
            .filter(|c| c.is_ascii_digit())
            .collect();
        digits.parse::<u64>().ok()
    };
    number_after("maximum context length is")
        .or_else(|| number_after("configured limit of"))
        .or_else(|| number_after("context length of"))
        .or_else(|| {
            // Anthropic: "N tokens > LIMIT maximum".
            let before = message.find(" maximum")?;
            let digits: String = message[..before]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            message[..before]
                .trim_end_matches(|c: char| c.is_ascii_digit())
                .ends_with("> ")
                .then(|| digits.parse().ok())
                .flatten()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded error bodies from each server, as they arrive.
    #[test]
    fn known_servers_overflow_formats_are_recognized_with_their_limit() {
        let cases = [
            // OpenAI, older models.
            (
                r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, your messages resulted in 9013 tokens. Please reduce the length of the messages.","type":"invalid_request_error","param":"messages","code":"context_length_exceeded"}}"#,
                Some(8192),
            ),
            // OpenAI, newer models.
            (
                r#"{"error":{"message":"Input tokens exceed the configured limit of 272000 tokens. Your messages resulted in 290102 tokens. Please reduce the length of the messages.","type":"invalid_request_error","param":"messages","code":"context_length_exceeded"}}"#,
                Some(272_000),
            ),
            // Anthropic.
            (
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 208437 tokens > 200000 maximum"}}"#,
                Some(200_000),
            ),
            // llama.cpp server.
            (
                r#"{"error":{"code":400,"message":"the request exceeds the available context size, try increasing it","type":"exceed_context_size_error","n_prompt_tokens":5120,"n_ctx":4096}}"#,
                Some(4096),
            ),
            // vLLM.
            (
                r#"{"object":"error","message":"This model's maximum context length is 32768 tokens. However, you requested 40112 tokens (36016 in the messages, 4096 in the completion). Please reduce the length of the messages or completion.","type":"BadRequestError","param":null,"code":400}"#,
                Some(32_768),
            ),
            // OpenRouter.
            (
                r#"{"error":{"message":"This endpoint's maximum context length is 131,072 tokens. However, you requested about 140,201 tokens (136,105 of text input, 4,096 in the output). Please reduce the length of either one.","code":400}}"#,
                Some(131_072),
            ),
            // Ollama (OpenAI-compatible endpoint).
            (
                r#"{"error":{"message":"the input length exceeds the context length","type":"api_error"}}"#,
                None,
            ),
        ];
        for (body, limit) in cases {
            let found = detect(body);
            assert!(found.is_some(), "not recognized: {body}");
            assert_eq!(found.unwrap().1, limit, "{body}");
        }
    }

    /// Other 400s stay what they are: a false match would compact a
    /// history for nothing.
    #[test]
    fn unrelated_errors_are_never_an_overflow() {
        for body in [
            r#"{"error":{"message":"Invalid value for 'temperature': must be between 0 and 2.","type":"invalid_request_error","code":"invalid_value"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: text content blocks must be non-empty"}}"#,
            r#"{"error":{"message":"The model `gpt-9` does not exist","type":"invalid_request_error","code":"model_not_found"}}"#,
            r#"{"error":{"message":"max_tokens is too large: 200000. This model supports at most 16384 completion tokens.","type":"invalid_request_error"}}"#,
            "Bad Request",
            "",
        ] {
            assert_eq!(detect(body), None, "{body}");
        }
    }
}
