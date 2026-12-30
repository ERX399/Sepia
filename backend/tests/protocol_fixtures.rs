use sepia_gateway::protocol::{
    FinishReason, Protocol, StreamEvent, decode_request, decode_response, decode_sse,
    encode_response, encode_sse,
};
use serde_json::{Value, json};

fn value(input: &str) -> Value {
    serde_json::from_str(input).unwrap()
}

fn payloads(wire: &str) -> Vec<Value> {
    wire.split("\n\n")
        .filter_map(|block| {
            let data = block
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .collect::<Vec<_>>()
                .join("\n");
            (!data.is_empty() && data != "[DONE]").then(|| serde_json::from_str(&data).unwrap())
        })
        .collect()
}

const OPENAI_JSON: &str = r#"{"id":"chatcmpl-B9sVn0cQ","object":"chat.completion","created":1741470000,"model":"gpt-4o-2024-08-06","choices":[{"index":0,"message":{"role":"assistant","content":"Hello from OpenAI"},"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":4,"total_tokens":13}}"#;

const ANTHROPIC_JSON: &str = r#"{"id":"msg_01X5fP3y","type":"message","role":"assistant","model":"claude-3-5-sonnet-20241022","content":[{"type":"text","text":"Hello from Anthropic"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":5}}"#;

const GEMINI_JSON: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hello from Gemini"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3,"totalTokenCount":10},"modelVersion":"gemini-2.0-flash"}"#;

const ANTHROPIC_SSE: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_01X5fP3y","type":"message","role":"assistant","model":"claude-3-5-sonnet-20241022","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":25,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: ping
data: {"type":"ping"}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"!"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":15}}

event: message_stop
data: {"type":"message_stop"}
"#;

const OPENAI_SSE: &str = r#"data: {"id":"chatcmpl-B9sVn0cQ","object":"chat.completion.chunk","created":1741470000,"model":"gpt-4o-2024-08-06","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}],"usage":null}

data: {"id":"chatcmpl-B9sVn0cQ","object":"chat.completion.chunk","created":1741470000,"model":"gpt-4o-2024-08-06","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}],"usage":null}

data: {"id":"chatcmpl-B9sVn0cQ","object":"chat.completion.chunk","created":1741470000,"model":"gpt-4o-2024-08-06","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":null}

data: {"id":"chatcmpl-B9sVn0cQ","object":"chat.completion.chunk","created":1741470000,"model":"gpt-4o-2024-08-06","choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2,"total_tokens":9}}

data: [DONE]

"#;

#[test]
fn decodes_captured_native_json_responses() {
    let openai = decode_response(Protocol::OpenAI, value(OPENAI_JSON)).unwrap();
    assert_eq!(openai.text, "Hello from OpenAI");
    assert_eq!(openai.input_tokens, 9);
    assert_eq!(openai.output_tokens, 4);
    assert_eq!(openai.finish_reason, FinishReason::Stop);

    let anthropic = decode_response(Protocol::Anthropic, value(ANTHROPIC_JSON)).unwrap();
    assert_eq!(anthropic.text, "Hello from Anthropic");
    assert_eq!(anthropic.input_tokens, 12);
    assert_eq!(anthropic.output_tokens, 5);
    assert_eq!(anthropic.finish_reason, FinishReason::Stop);

    let gemini = decode_response(Protocol::Gemini, value(GEMINI_JSON)).unwrap();
    assert_eq!(gemini.text, "Hello from Gemini");
    assert_eq!(gemini.input_tokens, 7);
    assert_eq!(gemini.output_tokens, 3);
    assert_eq!(gemini.finish_reason, FinishReason::Stop);
}

#[test]
fn anthropic_stream_uses_message_start_usage_and_cumulative_message_delta_usage() {
    let events = decode_sse(Protocol::Anthropic, ANTHROPIC_SSE).unwrap();
    assert_eq!(
        events,
        vec![
            StreamEvent::Start {
                id: "msg_01X5fP3y".into(),
                model: "claude-3-5-sonnet-20241022".into(),
            },
            StreamEvent::Delta("Hello".into()),
            StreamEvent::Delta("!".into()),
            StreamEvent::Usage {
                input_tokens: 25,
                output_tokens: 15,
                cached_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
            StreamEvent::Stop(FinishReason::Stop),
        ]
    );
}

#[test]
fn anthropic_cache_usage_normalizes_to_inclusive_input_and_splits_back_on_the_wire() {
    // Upstream Anthropic reports input EXCLUDING cache reads/writes; the
    // shared model folds them in so logs/totals/billing use one formula.
    let json = value(
        r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":20,"output_tokens":7,"cache_read_input_tokens":80,"cache_creation_input_tokens":40}}"#,
    );
    let decoded = decode_response(Protocol::Anthropic, json).unwrap();
    assert_eq!(decoded.input_tokens, 140);
    assert_eq!(decoded.cached_tokens, 80);
    assert_eq!(decoded.cache_write_tokens, 40);
    let encoded = encode_response(Protocol::Anthropic, &decoded);
    let expected = json!({"input_tokens":20,"output_tokens":7,
        "cache_read_input_tokens":80,"cache_creation_input_tokens":40});
    assert_eq!(encoded["usage"], expected);
    let reparsed = decode_response(Protocol::Anthropic, encoded).unwrap();
    assert_eq!(reparsed, decoded);

    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude\",\"usage\":{\"input_tokens\":20,\"output_tokens\":1,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":40}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let events = decode_sse(Protocol::Anthropic, sse).unwrap();
    let usage = events
        .iter()
        .rev()
        .find_map(|event| match event {
            StreamEvent::Usage {
                input_tokens,
                cached_tokens,
                cache_write_tokens,
                ..
            } => Some((*input_tokens, *cached_tokens, *cache_write_tokens)),
            _ => None,
        })
        .unwrap();
    // The output-only delta keeps the normalized input total.
    assert_eq!(usage, (140, 80, 40));
    let wire = encode_sse(Protocol::Anthropic, &events);
    let frames = payloads(&wire);
    let start = frames
        .iter()
        .find(|frame| frame["type"] == "message_start")
        .unwrap();
    assert_eq!(start["message"]["usage"], expected);
    let delta = frames
        .iter()
        .find(|frame| frame["type"] == "message_delta")
        .unwrap();
    assert_eq!(delta["usage"], expected);
    assert_eq!(decode_sse(Protocol::Anthropic, &wire).unwrap(), events);
}

#[test]
fn anthropic_cache_usage_omits_unused_fields() {
    for (usage, input) in [
        (json!({"input_tokens":10,"output_tokens":2}), 10),
        (
            json!({"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":4}),
            14,
        ),
        (
            json!({"input_tokens":10,"output_tokens":2,"cache_creation_input_tokens":3}),
            13,
        ),
        (
            json!({"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":4,"cache_creation_input_tokens":3}),
            17,
        ),
    ] {
        let native = json!({"content":[],"usage":usage});
        let decoded = decode_response(Protocol::Anthropic, native).unwrap();
        assert_eq!(decoded.input_tokens, input);
        assert_eq!(
            encode_response(Protocol::Anthropic, &decoded)["usage"],
            usage
        );
    }
}

#[test]
fn anthropic_encoding_has_required_start_usage_and_single_content_block_lifecycle() {
    let events = vec![
        StreamEvent::Start {
            id: "msg_out".into(),
            model: "claude-3-5-sonnet-20241022".into(),
        },
        StreamEvent::Delta("Hello".into()),
        StreamEvent::Delta("!".into()),
        StreamEvent::Usage {
            input_tokens: 25,
            output_tokens: 15,
            cached_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        },
        StreamEvent::Stop(FinishReason::Stop),
    ];
    let wire = encode_sse(Protocol::Anthropic, &events);
    assert_eq!(wire.matches("event: message_start\n").count(), 1);
    assert_eq!(wire.matches("event: content_block_start\n").count(), 1);
    assert_eq!(wire.matches("event: content_block_delta\n").count(), 2);
    assert_eq!(wire.matches("event: content_block_stop\n").count(), 1);
    assert_eq!(wire.matches("event: message_delta\n").count(), 1);
    assert_eq!(wire.matches("event: message_stop\n").count(), 1);

    let payloads = payloads(&wire);
    let types = payloads
        .iter()
        .map(|payload| payload["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        types,
        vec![
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
    );
    let expected = json!({"input_tokens":25,"output_tokens":15});
    assert_eq!(payloads[0]["message"]["usage"], expected);
    assert_eq!(payloads[5]["usage"], expected);
    assert_eq!(decode_sse(Protocol::Anthropic, &wire).unwrap(), events);
}

#[test]
fn anthropic_message_start_always_contains_usage() {
    let wire = encode_sse(
        Protocol::Anthropic,
        &[StreamEvent::Start {
            id: "msg_out".into(),
            model: "claude-3-5-sonnet-20241022".into(),
        }],
    );
    let payloads = payloads(&wire);
    assert_eq!(payloads[0]["type"].as_str(), Some("message_start"));
    assert!(payloads[0]["message"]["usage"].is_object());
    assert_eq!(
        payloads[0]["message"]["usage"]["input_tokens"].as_u64(),
        Some(0)
    );
    assert_eq!(
        payloads[0]["message"]["usage"]["output_tokens"].as_u64(),
        Some(0)
    );
}

#[test]
fn anthropic_incremental_encoding_starts_and_stops_the_text_block_once() {
    let mut encoder = sepia_gateway::protocol::SseEncoder::new(Protocol::Anthropic);
    let start = encoder.encode(&[StreamEvent::Start {
        id: "msg_out".into(),
        model: "claude-3-5-sonnet-20241022".into(),
    }]);
    let first = encoder.encode(&[StreamEvent::Delta("Hello".into())]);
    let second = encoder.encode(&[StreamEvent::Delta("!".into())]);
    let stop = encoder.encode(&[StreamEvent::Stop(FinishReason::Stop)]);
    let wire = format!("{start}{first}{second}{stop}");
    assert_eq!(wire.matches("event: content_block_start\n").count(), 1);
    assert_eq!(wire.matches("event: content_block_delta\n").count(), 2);
    assert_eq!(wire.matches("event: content_block_stop\n").count(), 1);
    assert_eq!(wire.matches("event: message_stop\n").count(), 1);
}

#[test]
fn openai_usage_null_is_ignored_and_native_usage_is_preserved() {
    let response = decode_response(
        Protocol::OpenAI,
        value(r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}],"usage":null}"#),
    )
    .unwrap();
    assert_eq!(response.text, "Hi");
    assert_eq!(response.input_tokens, 0);
    assert_eq!(response.output_tokens, 0);

    let events = decode_sse(Protocol::OpenAI, OPENAI_SSE).unwrap();
    assert_eq!(
        events,
        vec![
            StreamEvent::Start {
                id: "chatcmpl-B9sVn0cQ".into(),
                model: "gpt-4o-2024-08-06".into(),
            },
            StreamEvent::Delta("Hi".into()),
            StreamEvent::Stop(FinishReason::Stop),
            StreamEvent::Usage {
                input_tokens: 7,
                output_tokens: 2,
                cached_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, StreamEvent::Usage { .. }))
            .count(),
        1
    );
}

#[test]
fn gemini_accepts_usage_only_and_prompt_feedback_without_fabricated_text() {
    let usage_only = decode_response(
        Protocol::Gemini,
        value(r#"{"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":0,"totalTokenCount":11}}"#),
    )
    .unwrap();
    assert_eq!(usage_only.text, "");
    assert_eq!(usage_only.input_tokens, 11);
    assert_eq!(usage_only.output_tokens, 0);

    let blocked = decode_response(
        Protocol::Gemini,
        value(r#"{"promptFeedback":{"blockReason":"SAFETY","safetyRatings":[{"category":"HARM_CATEGORY_DANGEROUS_CONTENT","probability":"HIGH"}]}}"#),
    )
    .unwrap();
    assert_eq!(blocked.text, "");
    assert_eq!(blocked.finish_reason, FinishReason::Other);

    let empty = decode_response(Protocol::Gemini, value(r#"{"candidates":[]}"#)).unwrap();
    assert_eq!(empty.text, "");
    assert_eq!(empty.input_tokens, 0);
    assert_eq!(empty.output_tokens, 0);

    let usage_events = decode_sse(
        Protocol::Gemini,
        "data: {\"usageMetadata\":{\"promptTokenCount\":11,\"candidatesTokenCount\":4,\"totalTokenCount\":15}}\n\n",
    )
    .unwrap();
    assert_eq!(
        usage_events,
        vec![
            StreamEvent::Start {
                id: String::new(),
                model: String::new(),
            },
            StreamEvent::Usage {
                input_tokens: 11,
                output_tokens: 4,
                cached_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        ]
    );

    let blocked_events = decode_sse(
        Protocol::Gemini,
        "data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"}}\n\n",
    )
    .unwrap();
    assert_eq!(
        blocked_events,
        vec![
            StreamEvent::Start {
                id: String::new(),
                model: String::new(),
            },
            StreamEvent::Stop(FinishReason::Other),
        ]
    );
}

#[test]
fn accepts_tool_media_and_rejects_multiple_upstream_results() {
    assert!(decode_response(Protocol::OpenAI, value(r#"{"choices":[{},{}]}"#),).is_err());
    assert!(
        decode_response(
            Protocol::OpenAI,
            value(r#"{"choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"weather","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#),
        )
        .is_ok()
    );
    assert!(
        decode_response(
            Protocol::OpenAI,
            value(r#"{"choices":[{"index":0,"message":{"role":"assistant","content":[{"type":"image_url","image_url":{"url":"https://example.test/a.png"}}]},"finish_reason":"stop"}]}"#),
        )
        .is_ok()
    );
    assert!(decode_sse(Protocol::OpenAI, "data: {\"choices\":[{},{}]}\n\n",).is_err());
    assert!(
        decode_sse(
            Protocol::OpenAI,
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"weather\",\"arguments\":\"{}\"}}]}}]}\n\n",
        )
        .is_ok()
    );

    assert!(
        decode_response(
            Protocol::Anthropic,
            value(r#"{"id":"msg_1","content":[{"type":"tool_use","id":"toolu_1","name":"weather","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":3,"output_tokens":1}}"#),
        )
        .is_ok()
    );
    assert!(
        decode_sse(
            Protocol::Anthropic,
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"weather\",\"input\":{}}}\n\n",
        )
        .is_ok()
    );
    assert!(
        decode_sse(
            Protocol::Anthropic,
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
        )
        .is_ok()
    );

    assert!(
        decode_response(
            Protocol::Gemini,
            value(r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"weather","args":{}}}]},"finishReason":"STOP"}]}"#),
        )
        .is_ok()
    );
    assert!(
        decode_response(
            Protocol::Gemini,
            value(r#"{"candidates":[{"content":{"role":"model","parts":[{"inlineData":{"mimeType":"image/png","data":"AAAA"}}]},"finishReason":"STOP"}]}"#),
        )
        .is_ok()
    );
    assert!(
        decode_response(
            Protocol::Gemini,
            value(r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"one"}]},"finishReason":"STOP"},{"content":{"role":"model","parts":[{"text":"two"}]},"finishReason":"STOP"}]}"#),
        )
        .is_err()
    );
    assert!(
        decode_sse(
            Protocol::Gemini,
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"weather\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
        )
        .is_ok()
    );
}

#[test]
fn null_optional_unsupported_fields_are_ignored() {
    let openai = decode_request(
        Protocol::OpenAI,
        value(
            r#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"n":null,"stream":null,"stop":null,"tools":null,"response_format":null,"logprobs":null,"top_logprobs":null,"reasoning_effort":null,"tool_choice":null,"functions":null}"#,
        ),
        None,
    )
    .unwrap();
    assert!(!openai.stream);
    assert_eq!(openai.messages.len(), 1);

    let anthropic = decode_request(
        Protocol::Anthropic,
        value(
            r#"{"model":"alias","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"thinking":null,"tools":null,"stream":null,"system":null}"#,
        ),
        None,
    )
    .unwrap();
    assert!(!anthropic.stream);
    assert_eq!(anthropic.system, None);

    let gemini = decode_request(
        Protocol::Gemini,
        value(
            r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}],"safetySettings":null,"tools":null,"generationConfig":{"candidateCount":null,"thinkingConfig":null,"maxOutputTokens":null,"temperature":null}}"#,
        ),
        Some("gemini-2.0-flash"),
    )
    .unwrap();
    assert!(!gemini.stream);
    assert_eq!(gemini.max_tokens, None);
}

#[test]
fn malformed_present_optional_values_are_rejected() {
    for request in [
        json!({"model":"alias","messages":[{"role":"user","content":"hello"}],"n":"2"}),
        json!({"model":"alias","messages":[{"role":"user","content":"hello"}],"n":2}),
        json!({"model":"alias","messages":[{"role":"user","content":"hello"}],"stream":"true"}),
    ] {
        assert!(decode_request(Protocol::OpenAI, request, None).is_err());
    }
    assert!(
        decode_request(
            Protocol::Anthropic,
            json!({"model":"alias","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"stream":1}),
            None,
        )
        .is_err()
    );
    for request in [
        json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}],"generationConfig":{"candidateCount":"2"}}),
        json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}],"generationConfig":{"candidateCount":2}}),
    ] {
        assert!(decode_request(Protocol::Gemini, request, Some("gemini-2.0-flash")).is_err());
    }
}

#[test]
fn gemini_tool_prompt_counts_as_input_without_double_counting_cache() {
    for (tool_prompt, cached, input) in [(None, 4, 16), (Some(7), 0, 23), (Some(7), 4, 23)] {
        let mut usage = json!({
            "promptTokenCount":16, "cachedContentTokenCount":cached,
            "candidatesTokenCount":2, "totalTokenCount":input + 2
        });
        if let Some(count) = tool_prompt {
            usage["toolUsePromptTokenCount"] = json!(count);
        }
        let native = json!({"usageMetadata":usage});
        let response = decode_response(Protocol::Gemini, native.clone()).unwrap();
        assert_eq!(response.input_tokens, input);
        assert_eq!(response.cached_tokens, cached);
        assert_eq!(response.output_tokens, 2);
        let encoded = encode_response(Protocol::Gemini, &response);
        assert_eq!(encoded["usageMetadata"]["totalTokenCount"], input + 2);
        let reparsed = decode_response(Protocol::Gemini, encoded).unwrap();
        assert_eq!(reparsed.input_tokens, input);

        let events = decode_sse(Protocol::Gemini, &format!("data: {native}\n\n")).unwrap();
        assert!(events.contains(&StreamEvent::Usage {
            input_tokens: input,
            output_tokens: 2,
            cached_tokens: cached,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        }));
    }
}

#[test]
fn gemini_tool_prompt_rejects_invalid_and_overflowing_counts() {
    for count in [json!(-1), json!(i64::MAX), json!(u64::MAX)] {
        let native =
            json!({"usageMetadata":{"promptTokenCount":1,"toolUsePromptTokenCount":count}});
        assert!(decode_response(Protocol::Gemini, native).is_err());
    }
}

#[test]
fn gemini_usage_includes_thinking_in_output_and_splits_native_details() {
    for (candidates, thoughts, output, total) in [
        (20, 1000, 1020, 1120),
        (0, 1000, 1000, 1100),
        (20, 0, 20, 120),
    ] {
        let native = json!({"usageMetadata":{
            "promptTokenCount":100,"cachedContentTokenCount":40,
            "candidatesTokenCount":candidates,"thoughtsTokenCount":thoughts,
            "totalTokenCount":total
        }});
        let response = decode_response(Protocol::Gemini, native.clone()).unwrap();
        assert_eq!(response.input_tokens, 100);
        assert_eq!(response.output_tokens, output);
        assert_eq!(response.reasoning_tokens, thoughts);
        assert_eq!(response.cached_tokens, 40);
        let expected = &native["usageMetadata"];
        assert_eq!(
            &encode_response(Protocol::Gemini, &response)["usageMetadata"],
            expected
        );
        let events = decode_sse(Protocol::Gemini, &format!("data: {native}\n\n")).unwrap();
        assert!(events.contains(&StreamEvent::Usage {
            input_tokens: 100,
            output_tokens: output,
            cached_tokens: 40,
            cache_write_tokens: 0,
            reasoning_tokens: thoughts,
        }));
        let wire = encode_sse(Protocol::Gemini, &events);
        assert_eq!(&payloads(&wire).last().unwrap()["usageMetadata"], expected);
        let openai = payloads(&encode_sse(Protocol::OpenAI, &events));
        let usage = &openai
            .iter()
            .find(|frame| frame["usage"].is_object())
            .unwrap()["usage"];
        assert_eq!(usage["completion_tokens"], output);
        assert_eq!(
            usage["completion_tokens_details"]["reasoning_tokens"],
            thoughts
        );
    }
}

#[test]
fn anthropic_stream_retains_tool_blocks_and_usage_across_frames() {
    let mut encoder = sepia_gateway::protocol::SseEncoder::new(Protocol::Anthropic);
    let events = [
        StreamEvent::Start {
            id: "msg".into(),
            model: "model".into(),
        },
        StreamEvent::Delta("Before".into()),
        StreamEvent::ToolCallStart {
            index: 7,
            id: "a".into(),
            name: "first".into(),
        },
        StreamEvent::ToolCallStart {
            index: 9,
            id: "b".into(),
            name: "second".into(),
        },
        StreamEvent::ToolCallDelta {
            index: 7,
            arguments: "{}".into(),
        },
        StreamEvent::ToolCallDelta {
            index: 9,
            arguments: "{\"x\":1}".into(),
        },
        StreamEvent::ToolCallEnd { index: 7 },
        StreamEvent::Usage {
            input_tokens: 30,
            output_tokens: 12,
            cached_tokens: 5,
            cache_write_tokens: 3,
            reasoning_tokens: 0,
        },
        StreamEvent::Stop(FinishReason::ToolUse),
    ];
    let wire = events
        .iter()
        .map(|event| encoder.encode(std::slice::from_ref(event)))
        .collect::<String>();
    let frames = payloads(&wire);
    let starts = frames
        .iter()
        .filter(|v| v["type"] == "content_block_start")
        .collect::<Vec<_>>();
    assert_eq!(
        starts
            .iter()
            .map(|v| v["index"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    let stops = frames
        .iter()
        .filter(|v| v["type"] == "content_block_stop")
        .collect::<Vec<_>>();
    assert_eq!(
        stops
            .iter()
            .map(|v| v["index"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    let final_usage = &frames
        .iter()
        .rev()
        .find(|v| v["type"] == "message_delta")
        .unwrap()["usage"];
    assert_eq!(final_usage["input_tokens"], 22);
    assert_eq!(final_usage["output_tokens"], 12);
    assert_eq!(wire.matches("event: message_stop\n").count(), 1);
    let decoded = decode_sse(Protocol::Anthropic, &wire).unwrap();
    assert!(decoded.contains(&StreamEvent::ToolCallDelta {
        index: 1,
        arguments: "{}".into()
    }));
    assert!(decoded.contains(&StreamEvent::ToolCallDelta {
        index: 2,
        arguments: "{\"x\":1}".into()
    }));
}
#[test]
fn responses_done_only_function_call_recovers_complete_call() {
    let wire = concat!(
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_weather\",\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\\\"Paris\\\"}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"function_call\"}]}}\n\n"
    );
    assert_eq!(
        decode_sse(Protocol::OpenAIResponses, wire).unwrap(),
        vec![
            StreamEvent::ToolCallStart {
                index: 0,
                id: "call_weather".into(),
                name: "weather".into(),
            },
            StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "{\"city\":\"Paris\"}".into(),
            },
            StreamEvent::ToolCallEnd { index: 0 },
            StreamEvent::Stop(FinishReason::ToolUse),
        ]
    );
}

#[test]
fn responses_tool_arguments_are_emitted_once_from_deltas_or_done() {
    let added = r#"data: {"type":"response.output_item.added","output_index":3,"item":{"type":"function_call","call_id":"c","name":"f","arguments":""}}"#;
    let prefix = r#"data: {"type":"response.function_call_arguments.delta","output_index":3,"delta":"{\"x\":"}"#;
    let suffix =
        r#"data: {"type":"response.function_call_arguments.delta","output_index":3,"delta":"1}"}"#;
    let args_done = r#"data: {"type":"response.function_call_arguments.done","output_index":3,"arguments":"{\"x\":1}"}"#;
    let item_done = r#"data: {"type":"response.output_item.done","output_index":3,"item":{"type":"function_call","call_id":"c","name":"f","arguments":"{\"x\":1}"}}"#;

    let full: &[_] = &[(0, r#"{"x":1}"#)];
    let split: &[_] = &[(0, r#"{"x":"#), (0, "1}")];
    for (frames, expected) in [
        (vec![added, args_done], full),
        (vec![added, item_done], full),
        (vec![added, prefix, suffix, args_done, item_done], split),
        (vec![added, prefix, args_done, item_done], split),
        (vec![added, prefix, item_done], split),
        (vec![added, args_done, prefix, suffix, item_done], full),
        (vec![added, item_done, prefix, suffix], full),
        (vec![prefix, suffix, added, args_done, item_done], full),
        (vec![prefix, added, suffix, args_done, item_done], split),
        (vec![prefix, added, args_done, item_done], split),
        (vec![prefix, added, item_done], split),
        (vec![prefix, args_done, added, item_done], full),
        (
            vec![prefix, args_done, suffix, added, prefix, item_done],
            full,
        ),
        (vec![prefix, item_done], full),
    ] {
        let wire = frames.join("\n\n");
        let events = decode_sse(Protocol::OpenAIResponses, &wire).unwrap();
        let deltas: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ToolCallDelta { index, arguments } => {
                    Some((*index, arguments.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(deltas, expected, "{wire}");
    }
}

#[test]
fn sse_data_fields_accept_optional_space_and_multiline_json() {
    for (protocol, wire) in [
        (Protocol::OpenAI, OPENAI_SSE.to_owned()),
        (Protocol::Anthropic, ANTHROPIC_SSE.to_owned()),
        (Protocol::Gemini, format!("data: {GEMINI_JSON}\n\n")),
        (Protocol::OpenAIResponses, "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n".to_owned()),
    ] {
        let expected = decode_sse(protocol, &wire).unwrap();
        let mut count = 0;
        let mixed = wire.lines().map(|line| {
            if let Some(data) = line.strip_prefix("data: ") {
                count += 1;
                if count % 2 == 1 { return format!("data:{data}"); }
            }
            line.to_owned()
        }).collect::<Vec<_>>().join("\r\n");
        assert_eq!(decode_sse(protocol, &mixed).unwrap(), expected, "{protocol:?}");
    }
    let multiline = "event: ignored\ndata\nid: 1\ndata:{\ndata:  \"choices\": [{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]\ndata:}\n\n";
    assert_eq!(
        decode_sse(Protocol::OpenAI, multiline).unwrap(),
        vec![
            StreamEvent::Delta("ok".into()),
            StreamEvent::Stop(FinishReason::Stop)
        ]
    );
}

#[test]
fn gemini_thought_text_is_rejected_in_requests_json_and_streams() {
    let thought = json!({"thought":true,"text":"thinking summary"});
    let parts = json!([thought, {"text":"final answer"}]);
    let request = json!({"contents":[{"role":"model","parts":parts}]});
    assert_eq!(
        decode_request(Protocol::Gemini, request, Some("gemini-test")).unwrap_err(),
        "unsupported_feature: thinking"
    );
    let response =
        json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]});
    assert_eq!(
        decode_response(Protocol::Gemini, response.clone()).unwrap_err(),
        "unsupported_feature: thinking"
    );
    assert_eq!(
        decode_sse(Protocol::Gemini, &format!("data: {response}\n\n")).unwrap_err(),
        "unsupported_feature: thinking"
    );
}

#[test]
fn anthropic_stop_reasons_survive_json_and_stream_conversion() {
    for (stop_reason, stop_sequence, expected, chat_finish, status) in [
        (
            "stop_sequence",
            json!("END"),
            FinishReason::Stop,
            "stop",
            "completed",
        ),
        (
            "refusal",
            Value::Null,
            FinishReason::ContentFilter,
            "content_filter",
            "incomplete",
        ),
        (
            "pause_turn",
            Value::Null,
            FinishReason::PauseTurn,
            "stop",
            "completed",
        ),
        (
            "model_context_window_exceeded",
            Value::Null,
            FinishReason::ContextWindowExceeded,
            "length",
            "incomplete",
        ),
    ] {
        let decoded = decode_response(
            Protocol::Anthropic,
            json!({
                "id":"msg_1","type":"message","role":"assistant","model":"claude",
                "content":[{"type":"text","text":"hi"}],
                "stop_reason":stop_reason,"stop_sequence":stop_sequence.clone(),
                "usage":{"input_tokens":3,"output_tokens":2}
            }),
        )
        .unwrap();
        assert_eq!(decoded.finish_reason, expected, "{stop_reason}");
        let native = encode_response(Protocol::Anthropic, &decoded);
        assert_eq!(native["stop_reason"], stop_reason);
        assert_eq!(native["stop_sequence"], stop_sequence, "{stop_reason}");
        assert_eq!(native["content"][0]["text"], "hi");
        let roundtrip = decode_response(Protocol::Anthropic, native).unwrap();
        assert_eq!(roundtrip.finish_reason, expected, "{stop_reason}");
        let chat = encode_response(Protocol::OpenAI, &decoded);
        assert_eq!(chat["choices"][0]["finish_reason"], chat_finish);
        let responses = encode_response(Protocol::OpenAIResponses, &decoded);
        assert_eq!(responses["status"], status);
        assert_eq!(responses["output"][0]["status"], status);
        assert!(responses["error"].is_null());
        if stop_reason == "model_context_window_exceeded" {
            assert_eq!(
                responses["incomplete_details"]["reason"],
                "max_output_tokens"
            );
        }

        let events_wire: String = [
            json!({"type":"message_start","message":{"id":"msg_1","model":"claude","usage":{"input_tokens":3,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":stop_reason,"stop_sequence":stop_sequence.clone()},"usage":{"input_tokens":3,"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
        let events = decode_sse(Protocol::Anthropic, &events_wire).unwrap();
        assert_eq!(
            events.last().cloned(),
            Some(StreamEvent::Stop(expected)),
            "{stop_reason}"
        );
        let chat_wire = encode_sse(Protocol::OpenAI, &events);
        let chat_stop = payloads(&chat_wire)
            .into_iter()
            .find(|frame| !frame["choices"][0]["finish_reason"].is_null())
            .expect("chat finish frame");
        assert_eq!(chat_stop["choices"][0]["finish_reason"], chat_finish);
        let responses = payloads(&encode_sse(Protocol::OpenAIResponses, &events));
        let terminal = responses.last().unwrap();
        assert_eq!(terminal["type"], format!("response.{status}"));
        assert_eq!(terminal["response"]["status"], status);
        let native_wire = encode_sse(Protocol::Anthropic, &events);
        let native_frames = payloads(&native_wire);
        let native_delta = native_frames
            .iter()
            .find(|frame| frame["type"] == "message_delta")
            .expect("native message_delta");
        assert_eq!(
            native_delta["delta"]["stop_reason"],
            if stop_reason == "stop_sequence" {
                "end_turn"
            } else {
                stop_reason
            }
        );
        let redecoded = decode_sse(Protocol::Anthropic, &native_wire).unwrap();
        assert_eq!(redecoded.last().cloned(), Some(StreamEvent::Stop(expected)));
    }
}

#[test]
fn anthropic_usage_frame_waits_for_block_close_and_terminal() {
    let mut encoder = sepia_gateway::protocol::SseEncoder::new(Protocol::Anthropic);
    let wire = [
        StreamEvent::Start {
            id: "msg".into(),
            model: "claude".into(),
        },
        StreamEvent::Delta("hello".into()),
        StreamEvent::Usage {
            input_tokens: 30,
            output_tokens: 12,
            cached_tokens: 5,
            cache_write_tokens: 3,
            reasoning_tokens: 0,
        },
        StreamEvent::Stop(FinishReason::Stop),
    ]
    .iter()
    .map(|event| encoder.encode(std::slice::from_ref(event)))
    .collect::<String>();
    let frames = payloads(&wire);
    let types = frames
        .iter()
        .map(|frame| frame["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        types,
        vec![
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
    );
    assert_eq!(wire.matches("event: message_delta\n").count(), 1);
    assert_eq!(wire.matches("event: message_stop\n").count(), 1);
    let delta = &frames[4];
    assert_eq!(delta["delta"]["stop_reason"], "end_turn");
    assert_eq!(
        delta["usage"],
        json!({"input_tokens":22,"output_tokens":12,
            "cache_read_input_tokens":5,"cache_creation_input_tokens":3})
    );
}

fn response_frame(event: Value) -> String {
    format!("data: {event}\n\n")
}

fn message_done(index: usize, parts: Value) -> String {
    response_frame(
        json!({"type":"response.output_item.done","output_index":index,
        "item":{"type":"message","content":parts}}),
    )
}

#[test]
fn responses_text_snapshots_recover_message_only_and_complete_once() {
    use sepia_gateway::protocol::SseDecoder;
    let part = json!({"type":"output_text","text":"全文"});
    let added = response_frame(
        json!({"type":"response.output_item.added","item":{"type":"message","content":[part]}}),
    );
    let delta = response_frame(json!({"type":"response.output_text.delta","delta":"全"}));
    let done = response_frame(json!({"type":"response.output_text.done","text":"全文"}));
    let item = message_done(0, json!([part]));
    let terminal = response_frame(
        json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
    );
    for (frames, expected) in [
        (vec![&item, &terminal], vec!["全文"]),
        (vec![&added, &done, &item, &terminal], vec!["全文"]),
        (vec![&delta, &done, &item, &terminal], vec!["全", "文"]),
        (
            vec![&delta, &item, &item, &done, &delta, &terminal],
            vec!["全", "文"],
        ),
        (vec![&done, &done, &item, &delta, &terminal], vec!["全文"]),
    ] {
        let mut decoder = SseDecoder::new(Protocol::OpenAIResponses);
        let mut wire = String::new();
        let mut events = Vec::new();
        for frame in frames {
            wire.push_str(frame);
            let step = decoder.decode(frame).unwrap();
            if frame == &added {
                assert!(step.is_empty());
            }
            events.extend(step);
        }
        assert_eq!(
            events,
            decode_sse(Protocol::OpenAIResponses, &wire).unwrap()
        );
        let mut expected: Vec<_> = expected
            .into_iter()
            .map(|text| StreamEvent::Delta(text.into()))
            .collect();
        expected.push(StreamEvent::Stop(FinishReason::Stop));
        assert_eq!(events, expected);
    }
}

#[test]
fn responses_text_snapshots_keep_output_and_original_part_indices() {
    let frames = [
        response_frame(
            json!({"type":"response.output_text.delta","output_index":8,"content_index":1,"delta":"α"}),
        ),
        response_frame(
            json!({"type":"response.output_text.delta","output_index":2,"content_index":1,"delta":"B"}),
        ),
        response_frame(
            json!({"type":"response.output_text.done","output_index":2,"content_index":1,"text":"B"}),
        ),
        message_done(
            8,
            json!([{"type":"refusal","refusal":"hidden"},{"type":"output_text","text":"αβ"},{"type":"output_text","text":"C"}]),
        ),
        message_done(
            2,
            json!([{"type":"output_text","text":"D"},{"type":"output_text","text":"B"}]),
        ),
    ];
    let expected = ["α", "B", "β", "C", "D"].map(|s| StreamEvent::Delta(s.into()));
    assert_eq!(
        decode_sse(Protocol::OpenAIResponses, &frames.concat()).unwrap(),
        expected
    );
}

#[test]
fn responses_text_output_index_is_checked_before_deduplication() {
    let first = message_done(0, json!([{"type":"output_text","text":"甲"}]));
    for mut event in [
        json!({"type":"response.output_text.delta","delta":"乙"}),
        json!({"type":"response.output_text.done","text":"乙"}),
        json!({"type":"response.output_item.done","item":{"type":"message",
            "content":[{"type":"output_text","text":"乙"}]}}),
    ] {
        let decode = |event: &Value| {
            let wire = format!("{first}{}", response_frame(event.clone()));
            decode_sse(Protocol::OpenAIResponses, &wire)
        };
        let first_only = [StreamEvent::Delta("甲".into())];
        assert_eq!(decode(&event).unwrap(), first_only);
        event["output_index"] = Value::Null;
        assert_eq!(decode(&event).unwrap(), first_only);
        event["output_index"] = json!(1);
        assert_eq!(
            decode(&event).unwrap(),
            [
                StreamEvent::Delta("甲".into()),
                StreamEvent::Delta("乙".into())
            ]
        );
        for invalid in [
            json!("1"),
            json!(-1),
            json!(1.5),
            json!(18446744073709551616.0),
            #[cfg(target_pointer_width = "32")]
            json!(u64::from(u32::MAX) + 1),
        ] {
            event["output_index"] = invalid;
            assert!(
                decode(&event).unwrap_err().contains("output_index"),
                "{event}"
            );
        }
    }
}

#[test]
fn responses_text_rejects_invalid_output_index_only_before_terminal() {
    use sepia_gateway::protocol::SseDecoder;

    let message = json!({"type":"message","content":[{"type":"output_text","text":"全文"}]});
    let frames = [
        json!({"type":"response.output_text.delta","output_index":"1","delta":"全文"}),
        json!({"type":"response.output_text.done","output_index":"1","text":"全文"}),
        json!({"type":"response.output_item.done","output_index":"1","item":message}),
        json!({"type":"response.output_item.added","output_index":"1","item":message}),
    ]
    .map(response_frame);
    for frame in &frames {
        assert!(
            decode_sse(Protocol::OpenAIResponses, frame)
                .unwrap_err()
                .contains("output_index"),
            "{frame}"
        );
    }

    let delta = response_frame(json!({"type":"response.output_text.delta","delta":"全文"}));
    for (terminal, reason) in [
        (
            json!({"type":"response.completed","response":{"status":"completed"}}),
            FinishReason::Stop,
        ),
        (
            json!({"type":"response.incomplete","response":{"status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"}}}),
            FinishReason::Length,
        ),
    ] {
        let mut decoder = SseDecoder::new(Protocol::OpenAIResponses);
        let terminal = response_frame(terminal);
        assert_eq!(
            decoder.decode(&delta).unwrap(),
            [StreamEvent::Delta("全文".into())]
        );
        assert_eq!(
            decoder.decode(&terminal).unwrap(),
            [StreamEvent::Stop(reason)]
        );
        for frame in &frames {
            assert_eq!(decoder.decode(frame), Ok(Vec::new()), "{terminal} {frame}");
        }
        assert!(decoder.decode(&terminal).unwrap().is_empty());
    }
}

#[test]
fn responses_text_snapshots_reject_bad_parts_and_conflicting_prefixes() {
    let prefix = response_frame(json!({"type":"response.output_text.delta","delta":"abc"}));
    for bad in [
        response_frame(json!({"type":"response.output_text.done","text":"ab"})),
        message_done(0, json!([{"type":"output_text","text":"ABC"}])),
        message_done(0, json!([{"type":"output_text","text":false}])),
        message_done(0, json!([{"type":"output_text"}])),
    ] {
        assert!(decode_sse(Protocol::OpenAIResponses, &format!("{prefix}{bad}")).is_err());
    }
}

#[test]
fn responses_text_snapshots_bound_live_prefixes_and_completed_parts() {
    use sepia_gateway::protocol::SseDecoder;
    let mut decoder = SseDecoder::new(Protocol::OpenAIResponses);
    let chunk = "x".repeat(512 * 1024);
    let delta = |index| {
        response_frame(
            json!({"type":"response.output_text.delta","output_index":index,"delta":chunk}),
        )
    };
    let first = delta(0);
    let second = delta(1);
    decoder.decode(&first).unwrap();
    for _ in 0..31 {
        decoder.decode(&second).unwrap();
    }
    decoder
        .decode(&response_frame(
            json!({"type":"response.output_text.done","text":chunk}),
        ))
        .unwrap();
    decoder.decode(&second).unwrap();
    assert!(decoder.decode(&second).is_err_and(|e| e.contains("limit")));
    let mut decoder = SseDecoder::new(Protocol::OpenAIResponses);
    for i in 0..4096 {
        decoder
            .decode(&message_done(
                i,
                json!([{"type":"output_text","text":"ok"}]),
            ))
            .unwrap();
    }
    assert!(
        decoder
            .decode(&message_done(
                4096,
                json!([{"type":"output_text","text":"more"}])
            ))
            .unwrap_err()
            .contains("limit")
    );
}
