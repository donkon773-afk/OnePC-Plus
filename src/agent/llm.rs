//! Адаптеры протоколов нейросетей с потоковой выдачей и вызовом инструментов (tool calling):
//! - OpenAI-совместимый (LM Studio, Ollama, llama.cpp, vLLM, хаб BlackFox, OpenAI, Mistral, OpenRouter)
//! - Anthropic Messages API
//! - Google Gemini API
//! - CLI по подписке (Claude Code, Codex) — см. `cli.rs`

use crate::agent::{
    Attachment,
    http::{CancelToken, HttpRequest, send_stream},
    profiles::{ProviderKind, StoredProfile, redact_secrets},
    tools::ToolSpec,
};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct LlmToolCall {
    pub call_id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone)]
pub enum ChatMessage {
    User {
        text: String,
        attachments: Vec<Attachment>,
    },
    Assistant {
        text: String,
        tool_calls: Vec<LlmToolCall>,
    },
    ToolResult {
        call_id: String,
        name: String,
        output: String,
        ok: bool,
    },
}

#[derive(Debug, Default)]
pub struct ModelTurn {
    pub text: String,
    pub thinking: String,
    pub tool_calls: Vec<LlmToolCall>,
}

pub trait StreamSink {
    fn on_text(&mut self, chunk: &str);
    fn on_thinking(&mut self, chunk: &str);
}

fn is_text_mime(mime: &str, name: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    if m.starts_with("text/")
        || m.contains("json")
        || m.contains("xml")
        || m.contains("yaml")
        || m.contains("toml")
        || m.contains("csv")
        || m.contains("javascript")
    {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    [
        ".txt", ".md", ".rs", ".py", ".js", ".ts", ".json", ".toml", ".yaml", ".yml", ".csv",
        ".ini", ".log", ".ps1", ".bat", ".cmd", ".c", ".cpp", ".h", ".html", ".css",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

pub(crate) fn is_image_mime(mime: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    matches!(
        m.as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
    )
}

pub(crate) fn attachment_text_block(att: &Attachment) -> String {
    if is_text_mime(&att.mime, &att.name) {
        let preview = String::from_utf8_lossy(&att.bytes);
        let clipped: String = preview.chars().take(32_000).collect();
        crate::i18n::trs(format!(
            "\n[Вложение: {} ({})]\n{}\n",
            att.name, att.mime, clipped
        ))
    } else {
        crate::i18n::trs(format!(
            "\n[Двоичное вложение: {} ({}, {} байт)]\n",
            att.name,
            att.mime,
            att.bytes.len()
        ))
    }
}

pub fn stream_turn(
    profile: &StoredProfile,
    system_prompt: &str,
    history: &[ChatMessage],
    tools: &[ToolSpec],
    cancel: &Arc<CancelToken>,
    sink: &mut dyn StreamSink,
) -> Result<ModelTurn> {
    let secret = profile.api_key.as_str();
    let res = match profile.kind {
        ProviderKind::OpenAiCompat
        | ProviderKind::OpenAi
        | ProviderKind::Mistral
        | ProviderKind::OpenRouter => {
            stream_openai(profile, system_prompt, history, tools, cancel, sink)
        }
        ProviderKind::Anthropic => {
            stream_anthropic(profile, system_prompt, history, tools, cancel, sink)
        }
        ProviderKind::Gemini => stream_gemini(profile, system_prompt, history, tools, cancel, sink),
        ProviderKind::ClaudeCli | ProviderKind::CodexCli | ProviderKind::VibeCli => {
            crate::agent::cli::stream_turn(
                profile.kind,
                &profile.model,
                system_prompt,
                history,
                tools,
                cancel,
                sink,
            )
        }
    };
    res.map_err(|e| anyhow::anyhow!("{}", redact_secrets(&format!("{e:#}"), &[secret])))
}

// ============================================================================
// 1. OpenAI-совместимый API (Chat Completions + SSE + tools)
// ============================================================================

fn build_openai_messages(system_prompt: &str, history: &[ChatMessage]) -> Vec<Value> {
    let mut msgs = vec![json!({
        "role": "system",
        "content": system_prompt
    })];
    for m in history {
        match m {
            ChatMessage::User { text, attachments } => {
                let has_image = attachments.iter().any(|a| is_image_mime(&a.mime));
                if !has_image {
                    let mut combined = text.clone();
                    for att in attachments {
                        combined.push_str(&attachment_text_block(att));
                    }
                    msgs.push(json!({ "role": "user", "content": combined }));
                } else {
                    let mut parts = Vec::new();
                    let mut text_part = text.clone();
                    for att in attachments {
                        if !is_image_mime(&att.mime) {
                            text_part.push_str(&attachment_text_block(att));
                        }
                    }
                    if !text_part.is_empty() {
                        parts.push(json!({ "type": "text", "text": text_part }));
                    }
                    for att in attachments {
                        if is_image_mime(&att.mime) {
                            let data_uri =
                                format!("data:{};base64,{}", att.mime, B64.encode(&att.bytes));
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": data_uri }
                            }));
                        }
                    }
                    msgs.push(json!({ "role": "user", "content": parts }));
                }
            }
            ChatMessage::Assistant { text, tool_calls } => {
                if tool_calls.is_empty() {
                    msgs.push(json!({ "role": "assistant", "content": text }));
                } else {
                    let tc: Vec<Value> = tool_calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.call_id,
                                "type": "function",
                                "function": {
                                    "name": c.name,
                                    "arguments": c.args.to_string(),
                                }
                            })
                        })
                        .collect();
                    msgs.push(json!({
                        "role": "assistant",
                        "content": if text.is_empty() { Value::Null } else { Value::String(text.clone()) },
                        "tool_calls": tc
                    }));
                }
            }
            ChatMessage::ToolResult {
                call_id, output, ..
            } => {
                msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output
                }));
            }
        }
    }
    msgs
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    args_buf: String,
}

fn stream_openai(
    profile: &StoredProfile,
    system_prompt: &str,
    history: &[ChatMessage],
    tools: &[ToolSpec],
    cancel: &Arc<CancelToken>,
    sink: &mut dyn StreamSink,
) -> Result<ModelTurn> {
    let url = format!(
        "{}/chat/completions",
        profile.base_url.trim_end_matches('/')
    );
    let model = if profile.model.trim().is_empty() {
        "default"
    } else {
        profile.model.trim()
    };
    let tool_defs: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters
                }
            })
        })
        .collect();

    let payload = json!({
        "model": model,
        "messages": build_openai_messages(system_prompt, history),
        "tools": tool_defs,
        "tool_choice": "auto",
        "stream": true
    });
    let body = serde_json::to_vec(&payload)?;

    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "Accept".to_string(),
            "text/event-stream, application/json".to_string(),
        ),
    ];
    if !profile.api_key.trim().is_empty() {
        headers.push((
            "Authorization".into(),
            format!("Bearer {}", profile.api_key.trim()),
        ));
    }
    if profile.kind == ProviderKind::OpenRouter {
        headers.push(("X-Title".into(), "OnePC Plus".into()));
    }

    let req = HttpRequest {
        method: "POST",
        url: &url,
        headers: &headers,
        body: &body,
        connect_timeout_ms: 10_000,
        receive_timeout_ms: 120_000,
    };

    let mut turn = ModelTurn::default();
    let mut partials: Vec<PartialToolCall> = Vec::new();
    let mut raw_buf = Vec::new();
    let mut line_buf = String::new();
    let mut is_sse = false;

    let meta = send_stream(&req, Some(cancel), |meta, chunk| {
        if !(200..300).contains(&meta.status) {
            if raw_buf.len() < 32_768 {
                raw_buf.extend_from_slice(chunk);
            }
            return Ok(true);
        }
        if meta
            .content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            is_sse = true;
        }
        if !is_sse && raw_buf.is_empty() {
            let s = String::from_utf8_lossy(chunk);
            if s.trim_start().starts_with("data:") {
                is_sse = true;
            }
        }
        if !is_sse {
            raw_buf.extend_from_slice(chunk);
            return Ok(true);
        }
        line_buf.push_str(&String::from_utf8_lossy(chunk));
        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim_end_matches('\r').to_string();
            line_buf.drain(..=pos);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    apply_openai_chunk(&v, &mut turn, &mut partials, sink);
                }
            }
        }
        Ok(true)
    })?;

    if !(200..300).contains(&meta.status) {
        let msg = String::from_utf8_lossy(&raw_buf);
        bail!("HTTP {}: {}", meta.status, msg.trim());
    }

    if is_sse {
        if let Some(data) = line_buf.trim().strip_prefix("data:") {
            let data = data.trim();
            if !data.is_empty()
                && data != "[DONE]"
                && let Ok(v) = serde_json::from_str::<Value>(data)
            {
                apply_openai_chunk(&v, &mut turn, &mut partials, sink);
            }
        }
        for (idx, p) in partials.into_iter().enumerate() {
            if p.name.is_empty() {
                continue;
            }
            let args = parse_tool_args(&p.args_buf);
            let call_id = if p.id.is_empty() {
                format!("call_{idx}")
            } else {
                p.id
            };
            turn.tool_calls.push(LlmToolCall {
                call_id,
                name: p.name,
                args,
            });
        }
    } else if !raw_buf.is_empty() {
        let v: Value = serde_json::from_slice(&raw_buf)
            .context(crate::i18n::tr("Некорректный JSON-ответ от модели"))?;
        apply_openai_full(&v, &mut turn, sink);
    }

    Ok(turn)
}

fn apply_openai_chunk(
    v: &Value,
    turn: &mut ModelTurn,
    partials: &mut Vec<PartialToolCall>,
    sink: &mut dyn StreamSink,
) {
    let Some(delta) = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("delta"))
    else {
        return;
    };
    if let Some(r) = delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .and_then(|x| x.as_str())
        && !r.is_empty()
    {
        turn.thinking.push_str(r);
        sink.on_thinking(r);
    }
    if let Some(c) = delta.get("content").and_then(|x| x.as_str())
        && !c.is_empty()
    {
        turn.text.push_str(c);
        sink.on_text(c);
    }
    if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
        for tc in tcs {
            let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
            while partials.len() <= idx {
                partials.push(PartialToolCall::default());
            }
            let entry = &mut partials[idx];
            if let Some(id) = tc.get("id").and_then(|x| x.as_str())
                && !id.is_empty()
            {
                entry.id = id.to_string();
            }
            if let Some(func) = tc.get("function") {
                if let Some(name) = func.get("name").and_then(|x| x.as_str())
                    && !name.is_empty()
                {
                    entry.name.push_str(name);
                }
                if let Some(args) = func.get("arguments").and_then(|x| x.as_str()) {
                    entry.args_buf.push_str(args);
                }
            }
        }
    }
}

fn apply_openai_full(v: &Value, turn: &mut ModelTurn, sink: &mut dyn StreamSink) {
    let Some(msg) = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
    else {
        return;
    };
    if let Some(r) = msg
        .get("reasoning_content")
        .or_else(|| msg.get("reasoning"))
        .and_then(|x| x.as_str())
        && !r.is_empty()
    {
        turn.thinking.push_str(r);
        sink.on_thinking(r);
    }
    if let Some(c) = msg.get("content").and_then(|x| x.as_str())
        && !c.is_empty()
    {
        turn.text.push_str(c);
        sink.on_text(c);
    }
    if let Some(tcs) = msg.get("tool_calls").and_then(|x| x.as_array()) {
        for (idx, tc) in tcs.iter().enumerate() {
            let id = tc
                .get("id")
                .and_then(|x| x.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("call_{idx}"));
            if let Some(func) = tc.get("function")
                && let Some(name) = func.get("name").and_then(|x| x.as_str())
            {
                let args = match func.get("arguments") {
                    Some(Value::String(s)) => parse_tool_args(s),
                    Some(obj @ Value::Object(_)) => obj.clone(),
                    _ => json!({}),
                };
                turn.tool_calls.push(LlmToolCall {
                    call_id: id,
                    name: name.to_string(),
                    args,
                });
            }
        }
    }
}

// ============================================================================
// 2. Anthropic Messages API (/messages + SSE + tools)
// ============================================================================

fn build_anthropic_messages(history: &[ChatMessage]) -> Vec<Value> {
    let mut msgs = Vec::new();
    for m in history {
        match m {
            ChatMessage::User { text, attachments } => {
                let mut blocks = Vec::new();
                let mut combined = text.clone();
                for att in attachments {
                    if !is_image_mime(&att.mime) {
                        combined.push_str(&attachment_text_block(att));
                    }
                }
                if !combined.is_empty() {
                    blocks.push(json!({ "type": "text", "text": combined }));
                }
                for att in attachments {
                    if is_image_mime(&att.mime) {
                        blocks.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": att.mime,
                                "data": B64.encode(&att.bytes)
                            }
                        }));
                    }
                }
                msgs.push(json!({ "role": "user", "content": blocks }));
            }
            ChatMessage::Assistant { text, tool_calls } => {
                let mut blocks = Vec::new();
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                for tc in tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.call_id,
                        "name": tc.name,
                        "input": tc.args
                    }));
                }
                msgs.push(json!({ "role": "assistant", "content": blocks }));
            }
            ChatMessage::ToolResult {
                call_id,
                output,
                ok,
                ..
            } => {
                msgs.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": output,
                        "is_error": !ok
                    }]
                }));
            }
        }
    }
    msgs
}

fn stream_anthropic(
    profile: &StoredProfile,
    system_prompt: &str,
    history: &[ChatMessage],
    tools: &[ToolSpec],
    cancel: &Arc<CancelToken>,
    sink: &mut dyn StreamSink,
) -> Result<ModelTurn> {
    let url = format!("{}/messages", profile.base_url.trim_end_matches('/'));
    let model = if profile.model.trim().is_empty() {
        "claude-sonnet-4-20250514"
    } else {
        profile.model.trim()
    };
    let tool_defs: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters
            })
        })
        .collect();

    let payload = json!({
        "model": model,
        "max_tokens": 4096,
        "system": system_prompt,
        "messages": build_anthropic_messages(history),
        "tools": tool_defs,
        "stream": true
    });
    let body = serde_json::to_vec(&payload)?;

    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("anthropic-version".to_string(), "2023-06-01".to_string()),
        (
            "Accept".to_string(),
            "text/event-stream, application/json".to_string(),
        ),
    ];
    if !profile.api_key.trim().is_empty() {
        headers.push(("x-api-key".into(), profile.api_key.trim().to_string()));
    }

    let req = HttpRequest {
        method: "POST",
        url: &url,
        headers: &headers,
        body: &body,
        connect_timeout_ms: 10_000,
        receive_timeout_ms: 120_000,
    };

    let mut turn = ModelTurn::default();
    let mut partials: Vec<PartialToolCall> = Vec::new();
    let mut raw_buf = Vec::new();
    let mut line_buf = String::new();
    let mut is_sse = false;

    let meta = send_stream(&req, Some(cancel), |meta, chunk| {
        if !(200..300).contains(&meta.status) {
            if raw_buf.len() < 32_768 {
                raw_buf.extend_from_slice(chunk);
            }
            return Ok(true);
        }
        if meta
            .content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            is_sse = true;
        }
        if !is_sse && raw_buf.is_empty() {
            let s = String::from_utf8_lossy(chunk);
            if s.trim_start().starts_with("event:") || s.trim_start().starts_with("data:") {
                is_sse = true;
            }
        }
        if !is_sse {
            raw_buf.extend_from_slice(chunk);
            return Ok(true);
        }
        line_buf.push_str(&String::from_utf8_lossy(chunk));
        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim_end_matches('\r').to_string();
            line_buf.drain(..=pos);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    apply_anthropic_event(&v, &mut turn, &mut partials, sink);
                }
            }
        }
        Ok(true)
    })?;

    if !(200..300).contains(&meta.status) {
        let msg = String::from_utf8_lossy(&raw_buf);
        bail!("HTTP {}: {}", meta.status, msg.trim());
    }

    if is_sse {
        for (idx, p) in partials.into_iter().enumerate() {
            if p.name.is_empty() {
                continue;
            }
            turn.tool_calls.push(LlmToolCall {
                call_id: if p.id.is_empty() {
                    format!("toolu_{idx}")
                } else {
                    p.id
                },
                name: p.name,
                args: parse_tool_args(&p.args_buf),
            });
        }
    } else if !raw_buf.is_empty() {
        let v: Value = serde_json::from_slice(&raw_buf)
            .context(crate::i18n::tr("Некорректный JSON-ответ Anthropic"))?;
        if let Some(blocks) = v.get("content").and_then(|c| c.as_array()) {
            for (idx, b) in blocks.iter().enumerate() {
                match b.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(|x| x.as_str()) {
                            turn.text.push_str(t);
                            sink.on_text(t);
                        }
                    }
                    "thinking" => {
                        if let Some(t) = b.get("thinking").and_then(|x| x.as_str()) {
                            turn.thinking.push_str(t);
                            sink.on_thinking(t);
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = b.get("name").and_then(|x| x.as_str()) {
                            let id = b
                                .get("id")
                                .and_then(|x| x.as_str())
                                .map(String::from)
                                .unwrap_or_else(|| format!("toolu_{idx}"));
                            let args = b.get("input").cloned().unwrap_or_else(|| json!({}));
                            turn.tool_calls.push(LlmToolCall {
                                call_id: id,
                                name: name.to_string(),
                                args,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(turn)
}

fn apply_anthropic_event(
    v: &Value,
    turn: &mut ModelTurn,
    partials: &mut Vec<PartialToolCall>,
    sink: &mut dyn StreamSink,
) {
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match kind {
        "content_block_start" => {
            let idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
            if let Some(cb) = v.get("content_block")
                && cb.get("type").and_then(|t| t.as_str()) == Some("tool_use")
            {
                while partials.len() <= idx {
                    partials.push(PartialToolCall::default());
                }
                partials[idx].id = cb
                    .get("id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                partials[idx].name = cb
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
            }
        }
        "content_block_delta" => {
            let idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
            if let Some(delta) = v.get("delta") {
                match delta.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(|x| x.as_str()) {
                            turn.text.push_str(t);
                            sink.on_text(t);
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = delta.get("thinking").and_then(|x| x.as_str()) {
                            turn.thinking.push_str(t);
                            sink.on_thinking(t);
                        }
                    }
                    "input_json_delta" => {
                        if let Some(pj) = delta.get("partial_json").and_then(|x| x.as_str()) {
                            while partials.len() <= idx {
                                partials.push(PartialToolCall::default());
                            }
                            partials[idx].args_buf.push_str(pj);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

// ============================================================================
// 3. Google Gemini API (:streamGenerateContent?alt=sse + functionDeclarations)
// ============================================================================

fn build_gemini_contents(history: &[ChatMessage]) -> Vec<Value> {
    let mut contents = Vec::new();
    for m in history {
        match m {
            ChatMessage::User { text, attachments } => {
                let mut parts = Vec::new();
                let mut combined = text.clone();
                for att in attachments {
                    if !is_image_mime(&att.mime) {
                        combined.push_str(&attachment_text_block(att));
                    }
                }
                if !combined.is_empty() {
                    parts.push(json!({ "text": combined }));
                }
                for att in attachments {
                    if is_image_mime(&att.mime) {
                        parts.push(json!({
                            "inlineData": {
                                "mimeType": att.mime,
                                "data": B64.encode(&att.bytes)
                            }
                        }));
                    }
                }
                contents.push(json!({ "role": "user", "parts": parts }));
            }
            ChatMessage::Assistant { text, tool_calls } => {
                let mut parts = Vec::new();
                if !text.is_empty() {
                    parts.push(json!({ "text": text }));
                }
                for tc in tool_calls {
                    parts.push(json!({
                        "functionCall": {
                            "name": tc.name,
                            "args": tc.args
                        }
                    }));
                }
                contents.push(json!({ "role": "model", "parts": parts }));
            }
            ChatMessage::ToolResult { name, output, .. } => {
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": name,
                            "response": { "output": output }
                        }
                    }]
                }));
            }
        }
    }
    contents
}

fn stream_gemini(
    profile: &StoredProfile,
    system_prompt: &str,
    history: &[ChatMessage],
    tools: &[ToolSpec],
    cancel: &Arc<CancelToken>,
    sink: &mut dyn StreamSink,
) -> Result<ModelTurn> {
    let model = if profile.model.trim().is_empty() {
        "gemini-2.5-flash"
    } else {
        profile.model.trim()
    };
    let url = format!(
        "{}/models/{}:streamGenerateContent?alt=sse",
        profile.base_url.trim_end_matches('/'),
        model
    );
    let decls: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters
            })
        })
        .collect();

    let payload = json!({
        "systemInstruction": {
            "parts": [{ "text": system_prompt }]
        },
        "contents": build_gemini_contents(history),
        "tools": [{ "functionDeclarations": decls }]
    });
    let body = serde_json::to_vec(&payload)?;

    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "Accept".to_string(),
            "text/event-stream, application/json".to_string(),
        ),
    ];
    if !profile.api_key.trim().is_empty() {
        headers.push(("x-goog-api-key".into(), profile.api_key.trim().to_string()));
    }

    let req = HttpRequest {
        method: "POST",
        url: &url,
        headers: &headers,
        body: &body,
        connect_timeout_ms: 10_000,
        receive_timeout_ms: 120_000,
    };

    let mut turn = ModelTurn::default();
    let mut raw_buf = Vec::new();
    let mut line_buf = String::new();
    let mut is_sse = false;

    let meta = send_stream(&req, Some(cancel), |meta, chunk| {
        if !(200..300).contains(&meta.status) {
            if raw_buf.len() < 32_768 {
                raw_buf.extend_from_slice(chunk);
            }
            return Ok(true);
        }
        if meta
            .content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            is_sse = true;
        }
        if !is_sse && raw_buf.is_empty() {
            let s = String::from_utf8_lossy(chunk);
            if s.trim_start().starts_with("data:") {
                is_sse = true;
            }
        }
        if !is_sse {
            raw_buf.extend_from_slice(chunk);
            return Ok(true);
        }
        line_buf.push_str(&String::from_utf8_lossy(chunk));
        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim_end_matches('\r').to_string();
            line_buf.drain(..=pos);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    apply_gemini_chunk(&v, &mut turn, sink);
                }
            }
        }
        Ok(true)
    })?;

    if !(200..300).contains(&meta.status) {
        let msg = String::from_utf8_lossy(&raw_buf);
        bail!("HTTP {}: {}", meta.status, msg.trim());
    }

    if !is_sse && !raw_buf.is_empty() {
        let v: Value = serde_json::from_slice(&raw_buf)
            .context(crate::i18n::tr("Некорректный JSON-ответ Gemini"))?;
        if let Some(arr) = v.as_array() {
            for item in arr {
                apply_gemini_chunk(item, &mut turn, sink);
            }
        } else {
            apply_gemini_chunk(&v, &mut turn, sink);
        }
    }

    Ok(turn)
}

fn apply_gemini_chunk(v: &Value, turn: &mut ModelTurn, sink: &mut dyn StreamSink) {
    let Some(parts) = v
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    else {
        return;
    };
    for part in parts {
        if let Some(t) = part.get("text").and_then(|x| x.as_str())
            && !t.is_empty()
        {
            if part.get("thought").and_then(|b| b.as_bool()) == Some(true) {
                turn.thinking.push_str(t);
                sink.on_thinking(t);
            } else {
                turn.text.push_str(t);
                sink.on_text(t);
            }
        }
        if let Some(fc) = part.get("functionCall")
            && let Some(name) = fc.get("name").and_then(|x| x.as_str())
        {
            let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
            let idx = turn.tool_calls.len();
            turn.tool_calls.push(LlmToolCall {
                call_id: format!("gemini_{idx}"),
                name: name.to_string(),
                args,
            });
        }
    }
}

fn parse_tool_args(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| json!({ "raw": trimmed }))
}
