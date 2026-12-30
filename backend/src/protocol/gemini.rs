use super::model::*;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

fn generation_config(root: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut generation = Map::new();
    for field in ["generationConfig", "generation_config"] {
        let Some(config) = root.get(field).filter(|value| !value.is_null()) else {
            continue;
        };
        // Only normalize controls at the top level. Schemas and extensions are opaque.
        for (key, value) in object(config)? {
            let key = match key.as_str() {
                "candidate_count" => "candidateCount",
                "max_output_tokens" => "maxOutputTokens",
                "top_p" => "topP",
                "stop_sequences" => "stopSequences",
                other => other,
            };
            if let Some(previous) = generation.insert(key.into(), value.clone())
                && previous != *value
            {
                return Err("conflicting generationConfig fields".into());
            }
        }
    }
    Ok(generation)
}

fn remove_shared_generation_fields(config: &mut Map<String, Value>) {
    for key in ["maxOutputTokens", "temperature", "topP", "stopSequences"] {
        config.remove(key);
    }
}

fn system_text(value: Option<&Value>) -> Result<Option<String>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let parts = object(value)?
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|part| {
            let part = object(part)?;
            check_part_metadata(part)?;
            text(part.get("text"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(parts.join("\n")))
}

const INVALID_AUTO: &str = "invalid AUTO allowedFunctionNames";

fn auto_alias<'a>(
    parent: Option<&'a Value>,
    camel: &str,
    snake: &str,
) -> Result<Option<&'a Value>, String> {
    let first = parent.and_then(|value| value.get(camel));
    let second = parent.and_then(|value| value.get(snake));
    if let (Some(a), Some(b)) = (first, second)
        && a != b
    {
        return Err(INVALID_AUTO.into());
    }
    Ok(first.or(second))
}

fn auto_allowed_names(config: Option<&Value>, tools: &[Tool]) -> Result<Vec<String>, String> {
    let names = auto_alias(config, "allowedFunctionNames", "allowed_function_names")?;
    let Some(names) = names.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let names = names.as_array().ok_or(INVALID_AUTO)?;
    let mut seen = HashSet::new();
    let mut allowed = Vec::new();
    for item in names {
        let name = item.as_str().ok_or(INVALID_AUTO)?;
        if !seen.insert(name) {
            continue;
        }
        if name.trim().is_empty() || tools.iter().filter(|tool| tool.name == name).count() != 1 {
            return Err(INVALID_AUTO.into());
        }
        allowed.push(name.to_owned());
    }
    Ok(allowed)
}

pub fn decode_request(value: Value, path_model: Option<&str>) -> Result<ChatRequest, String> {
    let root = object(&value)?;
    let mut generation = generation_config(root)?;
    let max_tokens = max_tokens(generation.get("maxOutputTokens"))?;
    let temperature = optional_number(&generation, "temperature")?;
    let top_p = optional_number(&generation, "topP")?;
    let stop = stops(generation.get("stopSequences"))?;
    match optional_u64(&generation, "candidateCount")? {
        None => {
            generation.remove("candidateCount");
        }
        Some(1) => {}
        Some(_) => return Err("unsupported_feature: multiple candidates".into()),
    }
    remove_shared_generation_fields(&mut generation);
    for key in ["thinkingConfig", "thinking_config"] {
        if generation.get(key).is_some_and(Value::is_null) {
            generation.remove(key);
        }
    }
    let instruction = root.get("systemInstruction");
    let alias = root.get("system_instruction");
    // Check both sets of parts before comparing aliases so a signature cannot hide
    // behind an unsigned instruction with the same text.
    let system = system_text(instruction)?.or(system_text(alias)?);
    if instruction.is_some() && alias.is_some() && instruction != alias {
        return Err("conflicting systemInstruction and system_instruction".into());
    }
    let messages = root
        .get("contents")
        .and_then(Value::as_array)
        .ok_or("contents must be an array")?
        .iter()
        .map(|value| {
            let message = object(value)?;
            let role = match message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user")
            {
                "user" => Role::User,
                "model" => Role::Assistant,
                _ => return Err("unsupported_feature: content role".into()),
            };
            let content = message
                .get("parts")
                .and_then(Value::as_array)
                .ok_or("parts must be an array")?
                .iter()
                .map(content_block)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Message::with_content(role, content))
        })
        .collect::<Result<Vec<_>, String>>()?;
    if messages.is_empty() {
        return Err("contents must not be empty".into());
    }
    let mut tools = Vec::new();
    for tool in root
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for declaration in tool
            .get("functionDeclarations")
            .or_else(|| tool.get("function_declarations"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let declaration = object(declaration)?;
            tools.push(Tool {
                name: text(declaration.get("name"))?,
                anthropic_cache_control: None,
                description: declaration
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                parameters: declaration
                    .get("parameters")
                    .or_else(|| declaration.get("parametersJsonSchema"))
                    .cloned()
                    .unwrap_or_else(|| json!({"type":"object","properties":{}})),
            });
        }
    }
    let config = root
        .get("toolConfig")
        .or_else(|| root.get("tool_config"))
        .and_then(|config| {
            config
                .get("functionCallingConfig")
                .or_else(|| config.get("function_calling_config"))
        });
    let allowed_names = || {
        config
            .and_then(|config| {
                config
                    .get("allowedFunctionNames")
                    .or_else(|| config.get("allowed_function_names"))
            })
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let (tool_choice, allowed_tools) = match config
        .and_then(|config| config.get("mode"))
        .and_then(Value::as_str)
    {
        None | Some("AUTO" | "MODE_UNSPECIFIED") => {
            let outer = auto_alias(Some(&value), "toolConfig", "tool_config")?;
            let config = auto_alias(outer, "functionCallingConfig", "function_calling_config")?;
            (ToolChoice::Auto, auto_allowed_names(config, &tools)?)
        }
        Some("NONE") => (ToolChoice::None, Vec::new()),
        Some("ANY") => (ToolChoice::Required, allowed_names()),
        Some("VALIDATED") => (ToolChoice::Validated, allowed_names()),
        _ => return Err("invalid function calling mode".into()),
    };
    Ok(ChatRequest {
        model: path_model
            .map(str::to_owned)
            .filter(|s| !s.is_empty())
            .ok_or("model path is required")?,
        system,
        anthropic_system: Vec::new(),
        messages,
        max_tokens,
        temperature,
        top_p,
        stop,
        stream: false,
        tools,
        tool_choice,
        allowed_tools,
        passthrough: root
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "contents"
                        | "systemInstruction"
                        | "system_instruction"
                        | "generationConfig"
                        | "generation_config"
                        | "tools"
                        | "toolConfig"
                        | "tool_config"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        source_protocol: Protocol::Gemini,
        gemini_generation_extra: generation,
    })
}

fn check_part_metadata(part: &Map<String, Value>) -> Result<(), String> {
    if part.get("thought").and_then(Value::as_bool) == Some(true) {
        return Err("unsupported_feature: thinking".into());
    }
    if ["thoughtSignature", "thought_signature"]
        .iter()
        .any(|key| part.get(*key).is_some_and(|value| !value.is_null()))
    {
        return Err(UNSUPPORTED_GEMINI_SIGNATURE.into());
    }
    Ok(())
}

pub fn content_block(value: &Value) -> Result<ContentBlock, String> {
    let part = object(value)?;
    check_part_metadata(part)?;
    if let Some(text) = part.get("text") {
        return Ok(ContentBlock::Text(
            text.as_str().ok_or("text must be a string")?.into(),
        ));
    }
    if let Some(data) = part.get("inlineData").or_else(|| part.get("inline_data")) {
        let data = object(data)?;
        let media_type = data
            .get("mimeType")
            .or_else(|| data.get("mime_type"))
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        let data = text(data.get("data"))?;
        return Ok(if media_type.starts_with("image/") {
            ContentBlock::Image {
                url: None,
                data: Some(data),
                media_type,
                file_id: None,
            }
        } else if media_type.starts_with("audio/") {
            ContentBlock::Audio { data, media_type }
        } else {
            ContentBlock::File {
                url: None,
                data: Some(data),
                media_type: Some(media_type),
                filename: None,
                file_id: None,
            }
        });
    }
    if let Some(data) = part.get("fileData").or_else(|| part.get("file_data")) {
        let data = object(data)?;
        let url = data
            .get("fileUri")
            .or_else(|| data.get("file_uri"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let media_type = data
            .get("mimeType")
            .or_else(|| data.get("mime_type"))
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        return Ok(if media_type.starts_with("image/") {
            ContentBlock::Image {
                url,
                data: None,
                media_type,
                file_id: None,
            }
        } else {
            ContentBlock::File {
                url,
                data: None,
                media_type: Some(media_type),
                filename: None,
                file_id: None,
            }
        });
    }
    if let Some(call) = part
        .get("functionCall")
        .or_else(|| part.get("function_call"))
    {
        let call = object(call)?;
        return Ok(ContentBlock::ToolCall {
            id: call.get("id").and_then(Value::as_str).unwrap_or("").into(),
            name: text(call.get("name"))?,
            arguments: call
                .get("args")
                .cloned()
                .unwrap_or_else(|| json!({}))
                .to_string(),
        });
    }
    if let Some(result) = part
        .get("functionResponse")
        .or_else(|| part.get("function_response"))
    {
        let result = object(result)?;
        let response = result.get("response").cloned().unwrap_or_else(|| json!({}));
        let content = if response.as_object().is_some_and(|object| object.len() == 1) {
            response
                .get("result")
                .map(|result| {
                    if let Value::String(text) = result {
                        text.clone()
                    } else {
                        result.to_string()
                    }
                })
                .unwrap_or_else(|| response.to_string())
        } else {
            response.to_string()
        };
        return Ok(ContentBlock::ToolResult {
            call_id: result
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            name: result
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            content: vec![ContentBlock::Text(content)],
            anthropic_cache_control: Default::default(),
            is_error: false,
        });
    }
    Err("unsupported_feature: non-text content".into())
}

fn function_response_body(content: &str) -> Value {
    match serde_json::from_str::<Value>(content) {
        Ok(value) if value.get("result").is_some() => value,
        Ok(value) => json!({"result":value}),
        Err(_) => json!({"result":content}),
    }
}

fn function_response_value(call_id: &str, name: &str, content: &str) -> Value {
    json!({"functionResponse":{
        "id":call_id, "name":name, "response":function_response_body(content)
    }})
}

fn request_contents(request: &ChatRequest) -> Result<Vec<Value>, String> {
    // Keep invalid, ambiguous and completed IDs as None so reuse stays ambiguous.
    let mut calls: HashMap<&str, Option<&str>> = HashMap::new();
    let mut contents = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        if message.responses_reasoning.is_some() {
            continue;
        }
        let mut parts = Vec::with_capacity(message.content.len());
        for block in &message.content {
            match block {
                ContentBlock::AnthropicThinking(_) | ContentBlock::OpenAIReasoning(_) => continue,
                ContentBlock::ToolCall { id, name, .. }
                    if message.role == Role::Assistant && !id.trim().is_empty() =>
                {
                    calls
                        .entry(id.as_str())
                        .and_modify(|known| *known = None)
                        .or_insert_with(|| (!name.trim().is_empty()).then_some(name.as_str()));
                }
                ContentBlock::ToolResult {
                    call_id,
                    name,
                    content,
                    ..
                } => {
                    let explicit = name.as_deref().filter(|name| !name.trim().is_empty());
                    let known = if request.source_protocol == Protocol::OpenAI {
                        // A Chat tool message completes its call, even when it supplies a name.
                        calls.get_mut(call_id.as_str()).map(Option::take)
                    } else {
                        calls.get(call_id.as_str()).copied()
                    };
                    let resolved = match (known, explicit) {
                        (Some(Some(known)), None) => known,
                        (Some(Some(known)), Some(name)) if known == name => known,
                        (None, Some(name)) => name,
                        _ => return Err(UNRESOLVED_GEMINI_NAME.into()),
                    };
                    let content = tool_result_text(content);
                    parts.push(function_response_value(call_id, resolved, &content));
                    continue;
                }
                _ => {}
            }
            parts.push(content_block_value(block));
        }
        contents.push(json!({"role":gemini_role(message.role), "parts":parts}));
    }
    Ok(contents)
}

pub fn content_block_value(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::Text(text) => json!({"text":text}),
        ContentBlock::Image {
            url,
            data,
            media_type,
            ..
        } => {
            if let Some(url) = url {
                json!({"fileData":{"mimeType":media_type,"fileUri":url}})
            } else {
                json!({"inlineData":{"mimeType":media_type,"data":data}})
            }
        }
        ContentBlock::Audio { data, media_type } => {
            json!({"inlineData":{"mimeType":media_type,"data":data}})
        }
        ContentBlock::File {
            url,
            data,
            media_type,
            filename,
            ..
        } => {
            let media_type = media_type
                .as_deref()
                .filter(|mime| !mime.trim().is_empty())
                .unwrap_or("application/octet-stream");
            if let Some(url) = url {
                json!({"fileData":{"mimeType":media_type,"fileUri":url,"displayName":filename}})
            } else {
                json!({"inlineData":{"mimeType":media_type,"data":data,"displayName":filename}})
            }
        }
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } => {
            json!({"functionCall":{"id":id,"name":name,"args":serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({"value":arguments}))}})
        }
        ContentBlock::ToolResult {
            call_id,
            name,
            content,
            ..
        } => {
            let content = tool_result_text(content);
            match name {
                Some(name) => function_response_value(call_id, name, &content),
                None => {
                    json!({"functionResponse":{"id":call_id,"response":function_response_body(&content)}})
                }
            }
        }
        ContentBlock::AnthropicThinking(_) | ContentBlock::OpenAIReasoning(_) => Value::Null,
    }
}
pub fn encode_request(request: &ChatRequest, model: &str) -> Result<Value, String> {
    if model.is_empty() {
        return Err("upstream model is required".into());
    }
    let contents = request_contents(request)?;
    let mut config = if request.source_protocol == Protocol::Gemini {
        request.gemini_generation_extra.clone()
    } else {
        Map::new()
    };
    remove_shared_generation_fields(&mut config);
    if let Some(n) = request.max_tokens {
        config.insert("maxOutputTokens".into(), n.into());
    }
    if let Some(n) = request.temperature {
        config.insert("temperature".into(), n.into());
    }
    if let Some(n) = request.top_p {
        config.insert("topP".into(), n.into());
    }
    if !request.stop.is_empty() {
        config.insert("stopSequences".into(), json!(request.stop));
    }
    let mut value = json!({"contents":contents,"generationConfig":config});
    if let Some(text) = &request.system {
        value["systemInstruction"] = json!({"parts":[{"text":text}]});
    }
    if !request.tools.is_empty() {
        let restricted = request.restricted_gemini_auto();
        let declarations = request
            .tools
            .iter()
            .filter(|tool| !restricted || request.allowed_tools.contains(&tool.name))
            .map(|tool| json!({"name":tool.name,"description":tool.description,"parameters":tool.parameters}))
            .collect::<Vec<_>>();
        value["tools"] = json!([{"functionDeclarations":declarations}]);
    }
    if request.tool_choice != ToolChoice::Auto || !request.allowed_tools.is_empty() {
        let mode = match request.tool_choice {
            ToolChoice::Auto => "AUTO",
            ToolChoice::None => "NONE",
            ToolChoice::Required => "ANY",
            ToolChoice::Validated => "VALIDATED",
        };
        value["toolConfig"] = json!({"functionCallingConfig":{"mode":mode,"allowedFunctionNames":request.allowed_tools}});
    }
    value
        .as_object_mut()
        .unwrap()
        .extend(request.extensions_for(Protocol::Gemini));
    Ok(value)
}

pub fn decode_response(value: Value) -> Result<ChatResponse, String> {
    let root = object(&value)?;
    let candidates = root.get("candidates").and_then(Value::as_array);
    if candidates.is_some_and(|items| items.len() > 1) {
        return Err("unsupported_feature: multiple candidates".into());
    }
    let choice = candidates
        .and_then(|items| items.first())
        .map(object)
        .transpose()?;
    if choice.is_none()
        && root.get("promptFeedback").is_none()
        && root.get("usageMetadata").is_none()
        && !root.contains_key("candidates")
    {
        return Err("missing completion candidate".into());
    }
    let content = match choice.and_then(|choice| choice.get("content")) {
        None | Some(Value::Null) => Vec::new(),
        Some(content) => object(content)?
            .get("parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(content_block)
            .collect::<Result<Vec<_>, _>>()?,
    };
    let reason = choice
        .and_then(|choice| choice.get("finishReason"))
        .and_then(Value::as_str)
        .map(|reason| finish(Some(reason)))
        .unwrap_or(if root.get("promptFeedback").is_some() {
            FinishReason::Other
        } else {
            FinishReason::Stop
        });
    let (input_tokens, output_tokens) = usage(root, "promptTokenCount", "candidatesTokenCount")?;
    let metadata = root.get("usageMetadata").unwrap_or(&Value::Null);
    let (cached_tokens, cache_write_tokens, reasoning_tokens) = usage_details(metadata)?;
    // Cached content is already in the prompt count. Tool prompts are separate.
    let input_tokens = input_tokens
        .checked_add(usage_token(metadata, "toolUsePromptTokenCount")?)
        .ok_or("upstream input usage exceeds the gateway token limit")?;
    let output_tokens = output_tokens
        .checked_add(reasoning_tokens)
        .ok_or("upstream output usage exceeds the gateway token limit")?;
    validate_usage(
        input_tokens,
        output_tokens,
        cached_tokens,
        cache_write_tokens,
        reasoning_tokens,
    )?;
    let tool_use = content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
    let mut response = ChatResponse::from_content(
        String::new(),
        String::new(),
        content,
        if tool_use {
            FinishReason::ToolUse
        } else {
            reason
        },
        input_tokens,
        output_tokens,
    );
    response.cached_tokens = cached_tokens;
    response.cache_write_tokens = cache_write_tokens;
    response.reasoning_tokens = reasoning_tokens;
    Ok(response)
}
fn native_usage(input: u64, output: u64, cached: u64, reasoning: u64) -> Value {
    // The shared output is inclusive; Gemini's candidates exclude thoughts.
    json!({"promptTokenCount":input,"candidatesTokenCount":output.saturating_sub(reasoning),
        "thoughtsTokenCount":reasoning,"cachedContentTokenCount":cached,
        "totalTokenCount":input.saturating_add(output)})
}
pub fn encode_response(response: &ChatResponse) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":response.content.iter().filter(|block| !matches!(block, ContentBlock::AnthropicThinking(_) | ContentBlock::OpenAIReasoning(_))).map(content_block_value).collect::<Vec<_>>()},"finishReason":gemini_finish(response.finish_reason)}],
        "usageMetadata":native_usage(response.input_tokens, response.output_tokens, response.cached_tokens, response.reasoning_tokens)})
}
#[derive(Default)]
pub struct Encoder {
    calls: HashMap<usize, (String, String, String)>,
}

impl Encoder {
    pub fn encode(&mut self, events: &[StreamEvent]) -> Vec<(Option<&'static str>, Value)> {
        let usage = events.iter().rev().find_map(|event| {
            if let StreamEvent::Usage {
                input_tokens,
                output_tokens,
                cached_tokens,
                reasoning_tokens,
                ..
            } = event
            {
                Some(native_usage(
                    *input_tokens,
                    *output_tokens,
                    *cached_tokens,
                    *reasoning_tokens,
                ))
            } else {
                None
            }
        });
        let stop = events.iter().rev().find_map(|event| {
            if let StreamEvent::Stop(reason) = event {
                Some(*reason)
            } else {
                None
            }
        });
        let mut output = Vec::new();
        for event in events {
            match event {
            StreamEvent::Start { .. } | StreamEvent::Usage { .. } | StreamEvent::Stop(_) => {}
            StreamEvent::Delta(text) => output.push((None, json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]}}]}))),
            StreamEvent::Content(ContentBlock::AnthropicThinking(_) | ContentBlock::OpenAIReasoning(_)) => {}
            StreamEvent::Content(block) => output.push((None, json!({"candidates":[{"content":{"role":"model","parts":[content_block_value(block)]}}]}))),
            StreamEvent::ToolCallStart { index, id, name } => { self.calls.insert(*index, (id.clone(), name.clone(), String::new())); }
            StreamEvent::ToolCallDelta { index, arguments } => { if let Some(call) = self.calls.get_mut(index) { call.2.push_str(arguments); } }
            StreamEvent::ToolCallEnd { index } => { if let Some((id, name, arguments)) = self.calls.remove(index) { output.push((None, json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":id,"name":name,"args":serde_json::from_str::<Value>(&arguments).unwrap_or_else(|_| json!({"value":arguments}))}}]}}]}))); } }
        }
        }
        // Chat Completions has no per-call end event; its terminal event ends
        // every remaining call. Never flush at an arbitrary frame boundary.
        if stop.is_some() {
            let mut calls = self.calls.drain().collect::<Vec<_>>();
            calls.sort_unstable_by_key(|(index, _)| *index);
            for (_, (id, name, arguments)) in calls {
                output.push((None, json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":id,"name":name,"args":serde_json::from_str::<Value>(&arguments).unwrap_or_else(|_| json!({"value":arguments}))}}]}}]})));
            }
        }
        if let Some(reason) = stop {
            let mut response = json!({"candidates":[{"content":{"role":"model","parts":[]},"finishReason":gemini_finish(reason)}]});
            if let Some(usage) = usage {
                response["usageMetadata"] = usage;
            }
            output.push((None, response));
        } else if let Some(usage) = usage {
            output.push((None, json!({"usageMetadata":usage})));
        }
        output
    }
}
pub fn decode_sse(
    value: Value,
    started: &mut bool,
    had_tool_call: &mut bool,
    next_tool_index: &mut usize,
) -> Result<Vec<StreamEvent>, String> {
    let response = decode_response(value.clone())?;
    let mut output = Vec::new();
    if !*started {
        output.push(StreamEvent::Start {
            id: String::new(),
            model: String::new(),
        });
        *started = true;
    }
    let has_tool_call = response
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
    *had_tool_call |= has_tool_call;
    for block in response.content {
        match block {
            ContentBlock::Text(text) => output.push(StreamEvent::Delta(text)),
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => {
                let index = *next_tool_index;
                *next_tool_index += 1;
                output.push(StreamEvent::ToolCallStart { index, id, name });
                output.push(StreamEvent::ToolCallDelta { index, arguments });
                output.push(StreamEvent::ToolCallEnd { index });
            }
            block => output.push(StreamEvent::Content(block)),
        }
    }
    if response.input_tokens > 0 || response.output_tokens > 0 {
        output.push(StreamEvent::Usage {
            input_tokens: response.input_tokens,
            output_tokens: response.output_tokens,
            cached_tokens: response.cached_tokens,
            cache_write_tokens: response.cache_write_tokens,
            reasoning_tokens: response.reasoning_tokens,
        });
    }
    let has_finish = value.pointer("/candidates/0/finishReason").is_some()
        || value.get("promptFeedback").is_some();
    if has_finish {
        output.push(StreamEvent::Stop(
            if *had_tool_call && response.finish_reason == FinishReason::Stop {
                FinishReason::ToolUse
            } else {
                response.finish_reason
            },
        ));
    }
    Ok(output)
}
