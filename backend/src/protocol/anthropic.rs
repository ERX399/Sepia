use super::model::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use std::num::NonZeroU64;

fn content_block(value: &Value) -> Result<ContentBlock, String> {
    let part = object(value)?;
    match part
        .get("type")
        .and_then(Value::as_str)
        .ok_or("content type is required")?
    {
        "text" | "input_text" | "output_text" => Ok(ContentBlock::Text(text(part.get("text"))?)),
        "image" => {
            let source = object(part.get("source").ok_or("image source is required")?)?;
            match source.get("type").and_then(Value::as_str) {
                Some("base64") => Ok(ContentBlock::Image {
                    url: None,
                    data: Some(text(source.get("data"))?),
                    media_type: text(source.get("media_type"))?,
                    file_id: None,
                }),
                Some("url") => Ok(ContentBlock::Image {
                    url: Some(text(source.get("url"))?),
                    data: None,
                    media_type: "image/*".into(),
                    file_id: None,
                }),
                Some("file") => Ok(ContentBlock::Image {
                    url: None,
                    data: None,
                    media_type: "image/*".into(),
                    file_id: Some(text(source.get("file_id"))?),
                }),
                _ => Err("unsupported image source".into()),
            }
        }
        "document" => {
            let source = object(part.get("source").ok_or("document source is required")?)?;
            let (url, data, file_id, media_type) = match source.get("type").and_then(Value::as_str)
            {
                Some("base64") => (
                    None,
                    Some(text(source.get("data"))?),
                    None,
                    source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                ),
                Some("url") => (
                    Some(text(source.get("url"))?),
                    None,
                    None,
                    source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                ),
                Some("file") => (
                    None,
                    None,
                    Some(text(source.get("file_id"))?),
                    source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                ),
                Some("text") => (
                    None,
                    Some(
                        STANDARD.encode(
                            source
                                .get("data")
                                .and_then(Value::as_str)
                                .ok_or("text content is required")?,
                        ),
                    ),
                    None,
                    Some("text/plain".into()),
                ),
                _ => return Err("unsupported document source".into()),
            };
            Ok(ContentBlock::File {
                url,
                data,
                file_id,
                media_type,
                filename: part.get("title").and_then(Value::as_str).map(str::to_owned),
            })
        }
        "tool_use" => Ok(ContentBlock::ToolCall {
            id: text(part.get("id"))?,
            name: text(part.get("name"))?,
            arguments: part
                .get("input")
                .cloned()
                .unwrap_or_else(|| json!({}))
                .to_string(),
        }),
        "thinking" | "redacted_thinking" => Ok(ContentBlock::AnthropicThinking(value.clone())),
        "tool_result" => {
            let (content, anthropic_cache_control) = match part.get("content") {
                Some(Value::Array(parts)) => {
                    let blocks = parts
                        .iter()
                        .map(|part| match part.get("type").and_then(Value::as_str) {
                            Some("text" | "input_text" | "output_text" | "image" | "document") => {
                                content_block(part)
                            }
                            _ => Err("unsupported_feature: tool_result content block".into()),
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    let has_cache_control =
                        parts.iter().any(|part| part.get("cache_control").is_some());
                    // Keep the existing text-only representation, including for
                    // privacy checks that span multiple adjacent text parts.
                    let content = if blocks.iter().all(|block| block.as_text().is_some())
                        && !has_cache_control
                    {
                        vec![ContentBlock::Text(tool_result_text(&blocks))]
                    } else {
                        blocks
                    };
                    let cache_control = parts
                        .iter()
                        .enumerate()
                        .filter_map(|(index, part)| {
                            part.get("cache_control")
                                .map(|control| (index, control.clone()))
                        })
                        .collect();
                    (content, cache_control)
                }
                Some(Value::String(value)) => (vec![ContentBlock::text(value)], Default::default()),
                Some(value) => (
                    vec![ContentBlock::text(value.to_string())],
                    Default::default(),
                ),
                None => (vec![ContentBlock::text("")], Default::default()),
            };
            Ok(ContentBlock::ToolResult {
                call_id: text(part.get("tool_use_id"))?,
                name: None,
                content,
                anthropic_cache_control,
                is_error: part
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        }
        // Unknown content parts degrade to empty text so a future part type
        // never fails the whole request.
        _ => Ok(ContentBlock::Text(String::new())),
    }
}
fn content(value: Option<&Value>) -> Result<Vec<ContentBlock>, String> {
    match value {
        Some(Value::String(text)) => Ok(vec![ContentBlock::Text(text.clone())]),
        Some(Value::Array(parts)) => parts.iter().map(content_block).collect(),
        _ => Err("content is required".into()),
    }
}
pub fn decode_request(value: Value, path_model: Option<&str>) -> Result<ChatRequest, String> {
    let root = object(&value)?;
    let mut anthropic_system = Vec::new();
    let system = match root.get("system") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(parts)) => {
            let mut texts = Vec::new();
            for part in parts {
                if let ContentBlock::Text(text) = content_block(part)? {
                    anthropic_system.push(AnthropicSystemBlock {
                        newlines: text.matches('\n').count(),
                        cache_control: part.get("cache_control").cloned(),
                    });
                    texts.push(text);
                }
            }
            Some(texts.join("\n"))
        }
        _ => return Err("system must contain text".into()),
    };
    let messages = root
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("messages must be an array")?
        .iter()
        .map(|value| {
            let message = object(value)?;
            // `developer` is the newer OpenAI system alias; any other unknown
            // role maps to user instead of failing the request with a 400.
            let role = match message.get("role").and_then(Value::as_str) {
                Some("assistant") => Role::Assistant,
                _ => Role::User,
            };
            let body = message.get("content");
            let mut decoded = Message::with_content(role, content(body)?);
            if let Some(Value::Array(parts)) = body {
                for (index, part) in parts.iter().enumerate() {
                    if let Some(control) = part.get("cache_control") {
                        decoded
                            .anthropic_cache_control
                            .insert(index, control.clone());
                    }
                }
            }
            Ok(decoded)
        })
        .collect::<Result<Vec<_>, String>>()?;
    if messages.is_empty() {
        return Err("messages must not be empty".into());
    }
    let (tool_choice, allowed_tools) = match root.get("tool_choice") {
        None | Some(Value::Null) => (ToolChoice::Auto, Vec::new()),
        Some(Value::Object(choice)) => match choice.get("type").and_then(Value::as_str) {
            Some("auto") => (ToolChoice::Auto, Vec::new()),
            Some("none") => (ToolChoice::None, Vec::new()),
            Some("any") => (ToolChoice::Required, Vec::new()),
            Some("tool") => (ToolChoice::Required, vec![text(choice.get("name"))?]),
            _ => return Err("invalid tool_choice".into()),
        },
        Some(Value::String(choice)) => super::openai_tool_choice_for_anthropic(choice)?,
        _ => return Err("tool_choice must be an object".into()),
    };
    let tools = root
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|value| {
            let tool = object(value)?;
            Ok(Tool {
                name: text(tool.get("name"))?,
                anthropic_cache_control: tool.get("cache_control").cloned(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                parameters: tool
                    .get("input_schema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type":"object","properties":{}})),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(ChatRequest {
        model: path_model
            .map(str::to_owned)
            .or_else(|| root.get("model").and_then(Value::as_str).map(str::to_owned))
            .filter(|s| !s.is_empty())
            .ok_or("model is required")?,
        system,
        anthropic_system,
        messages,
        max_tokens: Some(max_tokens(root.get("max_tokens"))?.ok_or("max_tokens is required")?),
        temperature: optional_number(root, "temperature")?,
        top_p: optional_number(root, "top_p")?,
        stop: stops(root.get("stop_sequences"))?,
        stream: optional_bool(root, "stream")?.unwrap_or(false),
        tools,
        tool_choice,
        allowed_tools,
        passthrough: root
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "model"
                        | "system"
                        | "messages"
                        | "max_tokens"
                        | "temperature"
                        | "top_p"
                        | "stop_sequences"
                        | "stream"
                        | "tools"
                        | "tool_choice"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        source_protocol: Protocol::Anthropic,
        gemini_generation_extra: Default::default(),
    })
}
pub fn content_block_value(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::Text(text) => json!({"type":"text","text":text}),
        ContentBlock::Image {
            url,
            data,
            media_type,
            file_id,
        } => {
            json!({"type":"image","source":if let Some(data) = data { base64_source(data.clone(), media_type.clone()) } else if let Some(url) = url { json!({"type":"url","url":url}) } else { json!({"type":"file","file_id":file_id}) }})
        }
        ContentBlock::Audio { data, media_type } => {
            json!({"type":"document","source":base64_source(data.clone(), media_type.clone())})
        }
        ContentBlock::File {
            url,
            data,
            media_type,
            filename,
            file_id,
        } => {
            json!({"type":"document","title":filename,"source":if let Some(data) = data { base64_source(data.clone(), media_type.clone().unwrap_or_else(|| "application/octet-stream".into())) } else if let Some(url) = url { json!({"type":"url","url":url}) } else { json!({"type":"file","file_id":file_id}) }})
        }
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } => {
            json!({"type":"tool_use","id":id,"name":name,"input":serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({"value":arguments}))})
        }
        ContentBlock::ToolResult {
            call_id,
            content,
            anthropic_cache_control,
            is_error,
            ..
        } => {
            let content = match content.as_slice() {
                [ContentBlock::Text(text)] if anthropic_cache_control.is_empty() => {
                    Value::String(text.clone())
                }
                _ => Value::Array(
                    content
                        .iter()
                        .enumerate()
                        .map(|(index, block)| {
                            with_cache_control(
                                content_block_value(block),
                                anthropic_cache_control.get(&index),
                            )
                        })
                        .collect(),
                ),
            };
            json!({"type":"tool_result","tool_use_id":call_id,"content":content,"is_error":is_error})
        }
        ContentBlock::AnthropicThinking(value) => value.clone(),
        ContentBlock::OpenAIReasoning(_) => Value::Null,
    }
}
fn with_cache_control(mut block: Value, control: Option<&Value>) -> Value {
    if let Some(control) = control {
        block["cache_control"] = control.clone();
    }
    block
}

fn system_value(text: &str, blocks: &[AnthropicSystemBlock]) -> Value {
    let Some((last, prefix)) = blocks.split_last() else {
        return text.into();
    };
    // The shared prompt joins blocks with a newline. Split the current text
    // after redaction or rewrite, skipping newlines inside each original block.
    let mut parts = Vec::with_capacity(blocks.len());
    let mut rest = text;
    for block in prefix {
        let Some((end, _)) = rest.match_indices('\n').nth(block.newlines) else {
            return text.into();
        };
        parts.push(with_cache_control(
            json!({"type":"text","text":&rest[..end]}),
            block.cache_control.as_ref(),
        ));
        rest = &rest[end + 1..];
    }
    if !prefix.is_empty() && rest.matches('\n').count() != last.newlines {
        // A rewrite changed the layout. Never replay stale prompt text.
        return text.into();
    }
    parts.push(with_cache_control(
        json!({"type":"text","text":rest}),
        last.cache_control.as_ref(),
    ));
    Value::Array(parts)
}

pub fn encode_request(request: &ChatRequest, model: &str) -> Result<Value, String> {
    if model.is_empty() {
        return Err("upstream model is required".into());
    }
    let messages = request
        .messages
        .iter()
        .filter(|message| message.responses_reasoning.is_none())
        .map(|message| {
            let content = message
                .content
                .iter()
                .enumerate()
                .filter(|(_, block)| !matches!(block, ContentBlock::OpenAIReasoning(_)))
                .map(|(index, block)| {
                    with_cache_control(
                        content_block_value(block),
                        message.anthropic_cache_control.get(&index),
                    )
                })
                .collect::<Vec<_>>();
            json!({"role":anthropic_role(message.role),"content":content})
        })
        .collect::<Vec<_>>();
    let mut value = json!({"model":model,"messages":messages,"max_tokens":request.max_tokens.unwrap_or(1024),"stream":request.stream});
    let map = value.as_object_mut().unwrap();
    if let Some(text) = &request.system {
        map.insert(
            "system".into(),
            system_value(text, &request.anthropic_system),
        );
    }
    if let Some(n) = request.temperature {
        map.insert("temperature".into(), n.into());
    }
    if let Some(n) = request.top_p {
        map.insert("top_p".into(), n.into());
    }
    if !request.stop.is_empty() {
        map.insert("stop_sequences".into(), json!(request.stop));
    }
    let tools = request.non_gemini_tools().map(|tool| with_cache_control(
        json!({"name":tool.name,"description":tool.description,"input_schema":tool.parameters}),
        tool.anthropic_cache_control.as_ref(),
    )).collect::<Vec<_>>();
    if !tools.is_empty() {
        map.insert("tools".into(), Value::Array(tools));
    }
    if let Some(mode) = request.non_gemini_tool_mode("any") {
        let choice = if let Some(name) = request.allowed_tools.first() {
            json!({"type":"tool","name":name})
        } else {
            json!({"type":mode})
        };
        map.insert("tool_choice".into(), choice);
    }
    map.extend(request.extensions_for(Protocol::Anthropic));
    Ok(value)
}

/// Anthropic reports `input_tokens` EXCLUDING cache reads and writes. The
/// shared model normalizes to the OpenAI/Gemini convention (input INCLUDES
/// cached + cache-write) so logs, totals and billing use one formula across
/// protocols; the Anthropic wire encoders split the parts back out.
fn normalized_input(usage: &Value) -> Result<u64, String> {
    let raw = usage_token(usage, "input_tokens")?;
    let (cached, cache_write, _) = usage_details(usage)?;
    let input = raw
        .checked_add(cached)
        .and_then(|value| value.checked_add(cache_write))
        .ok_or("upstream input usage exceeds the gateway token limit")?;
    validate_usage(input, 0, cached, cache_write, 0)?;
    Ok(input)
}
pub fn decode_response(value: Value) -> Result<ChatResponse, String> {
    let root = object(&value)?;
    let content = root
        .get("content")
        .and_then(Value::as_array)
        .ok_or("missing content")?
        .iter()
        .map(content_block)
        .collect::<Result<Vec<_>, _>>()?;
    let (_, output_tokens) = usage(root, "input_tokens", "output_tokens")?;
    let input_tokens = root
        .get("usage")
        .map(normalized_input)
        .transpose()?
        .unwrap_or(0);
    let stop_reason = root.get("stop_reason").and_then(Value::as_str);
    let mut response = ChatResponse::from_content(
        root.get("id").and_then(Value::as_str).unwrap_or("").into(),
        root.get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        content,
        finish(stop_reason),
        input_tokens,
        output_tokens,
    );
    if stop_reason == Some("stop_sequence") {
        response.native_stop_sequence = root
            .get("stop_sequence")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if let Some(usage) = root.get("usage") {
        (
            response.cached_tokens,
            response.cache_write_tokens,
            response.reasoning_tokens,
        ) = usage_details(usage)?;
    }
    validate_usage(
        response.input_tokens,
        response.output_tokens,
        response.cached_tokens,
        response.cache_write_tokens,
        response.reasoning_tokens,
    )?;
    Ok(response)
}

#[derive(Default, serde::Serialize)]
struct NativeUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read_input_tokens: Option<NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation_input_tokens: Option<NonZeroU64>,
}

impl NativeUsage {
    fn new(input: u64, output: u64, cached: u64, cache_write: u64) -> Self {
        Self {
            input_tokens: input.saturating_sub(cached.saturating_add(cache_write)),
            output_tokens: output,
            cache_read_input_tokens: NonZeroU64::new(cached),
            cache_creation_input_tokens: NonZeroU64::new(cache_write),
        }
    }
}

pub fn encode_response(response: &ChatResponse) -> Value {
    let (stop_reason, stop_sequence) =
        match (&response.native_stop_sequence, response.finish_reason) {
            (Some(sequence), FinishReason::Stop) => {
                ("stop_sequence", Value::String(sequence.clone()))
            }
            _ => (anthropic_finish(response.finish_reason), Value::Null),
        };
    let usage = NativeUsage::new(
        response.input_tokens,
        response.output_tokens,
        response.cached_tokens,
        response.cache_write_tokens,
    );
    json!({"id":response.id,"type":"message","role":"assistant","model":response.model,"content":response.content.iter().filter(|block| !matches!(block, ContentBlock::OpenAIReasoning(_))).map(content_block_value).collect::<Vec<_>>(),"stop_reason":stop_reason,"stop_sequence":stop_sequence,"usage":usage})
}
#[derive(Default)]
pub struct Encoder {
    started: bool,
    stopped: bool,
    next_index: usize,
    text_index: Option<usize>,
    calls: std::collections::BTreeMap<usize, usize>,
    usage: NativeUsage,
}

impl Encoder {
    fn start_block(
        &mut self,
        output: &mut Vec<(Option<&'static str>, Value)>,
        block: Value,
    ) -> usize {
        let index = self.next_index;
        self.next_index += 1;
        output.push((
            Some("content_block_start"),
            json!({"type":"content_block_start","index":index,"content_block":block}),
        ));
        index
    }

    fn stop_block(output: &mut Vec<(Option<&'static str>, Value)>, index: usize) {
        output.push((
            Some("content_block_stop"),
            json!({"type":"content_block_stop","index":index}),
        ));
    }

    fn close_text(&mut self, output: &mut Vec<(Option<&'static str>, Value)>) {
        if let Some(index) = self.text_index.take() {
            Self::stop_block(output, index);
        }
    }

    pub fn encode(&mut self, events: &[StreamEvent]) -> Vec<(Option<&'static str>, Value)> {
        if self.stopped {
            return Vec::new();
        }
        let usage = events.iter().rev().find_map(|event| match event {
            StreamEvent::Usage {
                input_tokens,
                output_tokens,
                cached_tokens,
                cache_write_tokens,
                ..
            } => Some(NativeUsage::new(
                *input_tokens,
                *output_tokens,
                *cached_tokens,
                *cache_write_tokens,
            )),
            _ => None,
        });
        if let Some(usage) = usage {
            self.usage = usage;
        }
        let mut output = Vec::new();
        for event in events {
            match event {
                StreamEvent::Start { id, model } if !self.started => {
                    self.started = true;
                    output.push((Some("message_start"), json!({"type":"message_start","message":{"id":id,"type":"message","role":"assistant","model":model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":self.usage}})));
                    self.text_index =
                        Some(self.start_block(&mut output, json!({"type":"text","text":""})));
                }
                StreamEvent::Delta(text) | StreamEvent::Content(ContentBlock::Text(text)) => {
                    let index = match self.text_index {
                        Some(index) => index,
                        None => {
                            let index =
                                self.start_block(&mut output, json!({"type":"text","text":""}));
                            self.text_index = Some(index);
                            index
                        }
                    };
                    output.push((Some("content_block_delta"), json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}})));
                }
                StreamEvent::Content(ContentBlock::OpenAIReasoning(_)) => {}
                StreamEvent::Content(block) => {
                    self.close_text(&mut output);
                    let index = self.start_block(&mut output, content_block_value(block));
                    Self::stop_block(&mut output, index);
                }
                StreamEvent::ToolCallStart { index, id, name } => {
                    self.close_text(&mut output);
                    let wire_index = self.start_block(
                        &mut output,
                        json!({"type":"tool_use","id":id,"name":name,"input":{}}),
                    );
                    self.calls.insert(*index, wire_index);
                }
                StreamEvent::ToolCallDelta { index, arguments } => {
                    if let Some(index) = self.calls.get(index) {
                        output.push((Some("content_block_delta"), json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":arguments}})));
                    }
                }
                StreamEvent::ToolCallEnd { index } => {
                    if let Some(index) = self.calls.remove(index) {
                        Self::stop_block(&mut output, index);
                    }
                }
                StreamEvent::Stop(reason) => {
                    self.close_text(&mut output);
                    for (_, index) in std::mem::take(&mut self.calls) {
                        Self::stop_block(&mut output, index);
                    }
                    output.push((Some("message_delta"), json!({"type":"message_delta","delta":{"stop_reason":anthropic_finish(*reason)},"usage":self.usage})));
                    output.push((Some("message_stop"), json!({"type":"message_stop"})));
                    self.stopped = true;
                    break;
                }
                StreamEvent::Start { .. } | StreamEvent::Usage { .. } => {}
            }
        }
        output
    }
}
pub fn decode_sse(
    root: &Map<String, Value>,
    state: &mut super::AnthropicState,
) -> Result<Vec<StreamEvent>, String> {
    let mut output = Vec::new();
    match root.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            let message = root
                .get("message")
                .and_then(Value::as_object)
                .ok_or("missing message")?;
            if let Some(usage) = message.get("usage") {
                state.input_tokens = normalized_input(usage)?;
                state.output_tokens = usage_token(usage, "output_tokens")?;
                (state.cached_tokens, state.cache_write_tokens, _) = usage_details(usage)?;
                validate_usage(
                    state.input_tokens,
                    state.output_tokens,
                    state.cached_tokens,
                    state.cache_write_tokens,
                    0,
                )?;
            }
            output.push(StreamEvent::Start {
                id: message
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into(),
                model: message
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into(),
            });
        }
        Some("content_block_start") => {
            let index = root.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let block = object(root.get("content_block").ok_or("missing content block")?)?;
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    state.indices.insert(index, None);
                }
                Some("tool_use") => {
                    let id = text(block.get("id"))?;
                    let name = text(block.get("name"))?;
                    state
                        .indices
                        .insert(index, Some((id.clone(), name.clone())));
                    output.push(StreamEvent::ToolCallStart { index, id, name });
                }
                Some("thinking") => {
                    let mut native = Value::Object(block.clone());
                    let thinking = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let signature = block
                        .get("signature")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    native["thinking"] = String::new().into();
                    native["signature"] = String::new().into();
                    state.thinking.insert(index, (native, thinking, signature));
                }
                Some("redacted_thinking") => {
                    state.indices.insert(index, None);
                    output.push(StreamEvent::Content(ContentBlock::AnthropicThinking(
                        Value::Object(block.clone()),
                    )));
                }
                _ => {
                    output.push(StreamEvent::Content(content_block(&Value::Object(
                        block.clone(),
                    ))?));
                }
            }
        }
        Some("content_block_delta") => {
            let index = root.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let delta = object(root.get("delta").ok_or("missing content delta")?)?;
            if let Some((_, thinking, signature)) = state.thinking.get_mut(&index) {
                match delta.get("type").and_then(Value::as_str) {
                    Some("thinking_delta") => thinking.push_str(&text(delta.get("thinking"))?),
                    Some("signature_delta") => signature.push_str(&text(delta.get("signature"))?),
                    _ => return Err("unsupported content delta".into()),
                }
            } else {
                match delta.get("type").and_then(Value::as_str) {
                    None if delta.get("text").and_then(Value::as_str).is_some() => {
                        output.push(StreamEvent::Delta(text(delta.get("text"))?))
                    }
                    Some("text_delta") => output.push(StreamEvent::Delta(text(delta.get("text"))?)),
                    Some("input_json_delta") => output.push(StreamEvent::ToolCallDelta {
                        index,
                        arguments: text(delta.get("partial_json"))?,
                    }),
                    _ => return Err("unsupported content delta".into()),
                }
            }
        }
        Some("content_block_stop") => {
            let index = root.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some((mut block, thinking, signature)) = state.thinking.remove(&index) {
                block["thinking"] = thinking.into();
                block["signature"] = signature.into();
                output.push(StreamEvent::Content(ContentBlock::AnthropicThinking(block)));
            } else if state
                .indices
                .remove(&index)
                .is_some_and(|call| call.is_some())
            {
                output.push(StreamEvent::ToolCallEnd { index });
            }
        }
        Some("message_delta") => {
            if let Some(usage) = root.get("usage") {
                // Cache detail first: the normalized input is rebuilt from the
                // raw input plus the CURRENT cached/cache-write parts, so a
                // delta that only carries output_tokens keeps the earlier
                // input total instead of dropping the cache parts.
                let (cached, cache_write, _) = usage_details(usage)?;
                if cached > 0 {
                    state.cached_tokens = cached;
                }
                if cache_write > 0 {
                    state.cache_write_tokens = cache_write;
                }
                let raw = usage_token(usage, "input_tokens")?;
                if usage
                    .get("input_tokens")
                    .is_some_and(|value| !value.is_null())
                {
                    state.input_tokens = raw
                        .checked_add(state.cached_tokens)
                        .and_then(|value| value.checked_add(state.cache_write_tokens))
                        .ok_or("upstream input usage exceeds the gateway token limit")?;
                }
                let output_tokens = usage_token(usage, "output_tokens")?;
                if usage
                    .get("output_tokens")
                    .is_some_and(|value| !value.is_null())
                {
                    state.output_tokens = output_tokens;
                }
                validate_usage(
                    state.input_tokens,
                    state.output_tokens,
                    state.cached_tokens,
                    state.cache_write_tokens,
                    0,
                )?;
                output.push(StreamEvent::Usage {
                    input_tokens: state.input_tokens,
                    output_tokens: state.output_tokens,
                    cached_tokens: state.cached_tokens,
                    cache_write_tokens: state.cache_write_tokens,
                    reasoning_tokens: 0,
                });
            }
            if let Some(reason) = root
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(Value::as_str)
            {
                output.push(StreamEvent::Stop(finish(Some(reason))));
                state.finished = true;
            }
        }
        Some("message_stop") => {
            if !state.finished {
                output.push(StreamEvent::Stop(FinishReason::Stop));
                state.finished = true;
            }
        }
        Some("ping") => {}
        Some("error") => return Err("upstream stream error".into()),
        _ => return Err("unsupported upstream SSE event".into()),
    }
    Ok(output)
}
