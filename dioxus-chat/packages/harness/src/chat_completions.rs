//! Proveedor para API con el formato Chat Completions: Google Gemini, NEAR AI y servidores compatibles
//! (OpenRouter, Groq, Ollama, LM Studio…).

use crate::accounts::ProviderKind;
use crate::http;
use crate::message::{Block, Message, NativeContent, Role};
use crate::provider::{Provider, ProviderError, SearchAnswer, StreamChunk, TurnReply, TurnRequest, TurnStop, Usage, SEARCH_SYSTEM};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

pub struct ChatCompletions {
    id: &'static str,
    base_url: String,
    /// Vacía: no se envía (servidores locales).
    key: String,
    model: String,
}

impl ChatCompletions {
    pub fn new(
        id: &'static str,
        base_url: impl Into<String>,
        key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self { id, base_url: base_url.into(), key: key.into(), model: model.into() }
    }

    fn body(&self, request: &TurnRequest<'_>) -> Value {
        let mut messages = vec![json!({ "role": "system", "content": request.system })];
        messages.extend(request.messages.iter().flat_map(|m| self.to_wire(m)));
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !request.tools.is_empty() {
            body["tools"] = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        },
                    })
                })
                .collect();
        }
        body
    }

    fn to_wire(&self, message: &Message) -> Vec<Value> {
        if let Some(n) = message.native.as_ref().filter(|n| n.provider == self.id) {
            return n.content.clone();
        }
        if message.role == Role::Assistant {
            let mut out = json!({ "role": "assistant", "content": message.text() });
            let calls: Vec<Value> = message
                .tool_uses()
                .map(|(id, name, input)| {
                    json!({ "id": id, "type": "function", "function": { "name": name, "arguments": input.to_string() } })
                })
                .collect();
            if !calls.is_empty() {
                out["tool_calls"] = calls.into();
            }
            return vec![out];
        }
        message
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(json!({ "role": "user", "content": text })),
                Block::ToolResult { tool_use_id, content, is_error } => Some(json!({
                    "role": "tool",
                    "tool_call_id": tool_use_id,
                    "content": http::tool_output(content, *is_error),
                })),
                Block::ToolUse { .. } => None,
            })
            .collect()
    }
}

#[async_trait]
impl Provider for ChatCompletions {
    fn id(&self) -> &str {
        self.id
    }
    fn model(&self) -> &str {
        &self.model
    }

    /// Solo Gemini: el formato Chat Completions no tiene búsqueda, así que usa su API propia.
    fn can_search(&self) -> bool {
        self.id == ProviderKind::Gemini.id()
    }

    async fn search(&self, query: &str) -> Result<SearchAnswer, ProviderError> {
        if !self.can_search() {
            return Err(ProviderError::Other("Este servidor no ofrece búsqueda en internet".into()));
        }
        let base = self.base_url.trim_end_matches("/openai");
        let request =
            http::client().post(format!("{base}/interactions")).header("x-goog-api-key", &self.key).header("Api-Revision", "2026-05-20").json(&json!({
                "model": self.model,
                "system_instruction": SEARCH_SYSTEM,
                "input": query,
                "tools": [{ "type": "google_search" }],
                "store": false,
            }));
        let response = http::json(http::send(request).await?).await?;
        if response["status"] == "failed" {
            let detail = http::error_message(&response).unwrap_or_else(|| "Gemini no pudo buscar".into());
            return Err(ProviderError::Other(detail));
        }
        let mut answer = http::cited_answer(&response["steps"], "model_output", "text");
        answer.usage = search_usage(&response["usage"]);
        Ok(answer)
    }

    async fn turn(
        &self,
        request: TurnRequest<'_>,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<TurnReply, ProviderError> {
        let mut http_request =
            http::client().post(format!("{}/chat/completions", self.base_url)).json(&self.body(&request));
        if !self.key.is_empty() {
            http_request = http_request.bearer_auth(&self.key);
        }
        let mut events = http::events(http::send(http_request).await?);
        let mut reply = Partial::default();
        while let Some(chunk) = events.next().await {
            let chunk = chunk?;
            if let Some(e) = chunk.get("error").and_then(|_| http::error_message(&chunk)) {
                return Err(ProviderError::Other(e));
            }
            reply.add(&chunk, on_chunk);
        }
        reply.finish(self.id)
    }
}

/// Uso en la API propia de Gemini, donde el razonamiento y lo leído al buscar van aparte.
fn search_usage(usage: &Value) -> Usage {
    let count = |v: &Value| v.as_u64().unwrap_or(0);
    let cached = count(&usage["total_cached_tokens"]);
    let counts = usage["grounding_tool_count"].as_array().into_iter().flatten();
    Usage {
        input_tokens: (count(&usage["total_input_tokens"]) + count(&usage["total_tool_use_tokens"])).saturating_sub(cached),
        cached_input_tokens: cached,
        output_tokens: count(&usage["total_output_tokens"]) + count(&usage["total_thought_tokens"]),
        searches: counts.filter(|c| c["type"] == "google_search").map(|c| count(&c["count"])).sum(),
        ..Default::default()
    }
}

/// Respuesta a medio recibir.
#[derive(Default)]
struct Partial {
    text: String,
    reasoning: String,
    /// `(índice, llamada)`. La llamada conserva los campos propios del proveedor: Gemini adjunta
    /// ahí una firma que exige recibir de vuelta.
    calls: Vec<(u64, Map<String, Value>)>,
    finish: Option<String>,
    usage: Usage,
}

impl Partial {
    fn add(&mut self, chunk: &Value, on_chunk: &(dyn Fn(StreamChunk) + Send + Sync)) {
        if let Some(total) = chunk["usage"]["prompt_tokens"].as_u64() {
            let usage = &chunk["usage"];
            let count = |v: &Value| v.as_u64().unwrap_or(0);
            let details = &usage["prompt_tokens_details"];
            let (cached, written) = (count(&details["cached_tokens"]), count(&details["cache_write_tokens"]));
            // Por si el razonamiento solo se cuenta en el total.
            let output = count(&usage["completion_tokens"]).max(count(&usage["total_tokens"]).saturating_sub(total));
            self.usage = Usage {
                input_tokens: total.saturating_sub(cached + written),
                cached_input_tokens: cached,
                cache_write_tokens: written,
                output_tokens: output,
                searches: 0,
                reported_cost: usage["cost"].as_f64().filter(|c| *c >= 0.0),
            };
        }
        let choice = &chunk["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.into());
        }
        let delta = &choice["delta"];
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            self.text.push_str(t);
            on_chunk(StreamChunk::Text(t.into()));
        }
        if let Some(t) = delta["reasoning_content"].as_str().filter(|t| !t.is_empty()) {
            self.reasoning.push_str(t);
            on_chunk(StreamChunk::Progress(t.into()));
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            self.add_call(call);
        }
    }

    fn add_call(&mut self, delta: &Value) {
        let id = delta["id"].as_str().filter(|i| !i.is_empty());
        let index = delta["index"].as_u64();
        // Algunos servidores repiten u omiten el índice: un identificador nuevo es otra llamada.
        let found = self.calls.iter().rposition(|(i, call)| match (id, index) {
            (Some(id), _) if call["id"] != "" => call["id"] == id,
            (_, Some(index)) => *i == index,
            _ => true,
        });
        let at = found.unwrap_or_else(|| {
            let empty = json!({ "id": "", "type": "function", "function": { "name": "", "arguments": "" } });
            let Value::Object(empty) = empty else { unreachable!() };
            self.calls.push((index.unwrap_or(self.calls.len() as u64), empty));
            self.calls.len() - 1
        });
        let call = &mut self.calls[at].1;
        for (name, value) in delta.as_object().into_iter().flatten() {
            match name.as_str() {
                "index" | "type" => {}
                "id" => {
                    if let Some(id) = id {
                        call["id"] = id.into();
                    }
                }
                "function" => {
                    if let Some(n) = value["name"].as_str().filter(|n| !n.is_empty()) {
                        call["function"]["name"] = n.into();
                    }
                    if let Some(piece) = value["arguments"].as_str() {
                        let so_far = call["function"]["arguments"].as_str().unwrap_or_default();
                        call["function"]["arguments"] = format!("{so_far}{piece}").into();
                    }
                }
                _ => {
                    call.insert(name.clone(), value.clone());
                }
            }
        }
    }

    fn finish(mut self, provider: &str) -> Result<TurnReply, ProviderError> {
        let Some(finish) = self.finish else {
            return Err(ProviderError::Other("Se cortó la respuesta antes de terminar".into()));
        };
        let mut blocks = Vec::new();
        if !self.text.is_empty() {
            blocks.push(Block::Text { text: self.text.clone() });
        }
        for (i, (_, call)) in self.calls.iter_mut().enumerate() {
            if call["id"] == "" {
                call["id"] = format!("call_{i}").into();
            }
            let function = &mut call["function"];
            if function["arguments"] == "" {
                function["arguments"] = "{}".into();
            }
            let input = http::arguments(function["arguments"].as_str().unwrap_or_default());
            let name = function["name"].as_str().unwrap_or_default().to_string();
            blocks.push(Block::ToolUse { id: call["id"].as_str().unwrap_or_default().into(), name, input });
        }
        let stop = match finish.as_str() {
            // Hay servidores que terminan en `stop` aunque pidan herramientas.
            "stop" | "tool_calls" | "function_call" if !self.calls.is_empty() => TurnStop::ToolUse,
            "stop" => TurnStop::EndTurn,
            "length" => TurnStop::MaxTokens,
            "content_filter" => TurnStop::Refusal,
            other => TurnStop::Other(other.into()),
        };
        let mut message = json!({ "role": "assistant", "content": self.text });
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = self.reasoning.into();
        }
        if !self.calls.is_empty() {
            message["tool_calls"] = self.calls.into_iter().map(|(_, c)| Value::Object(c)).collect();
        }
        let native = NativeContent { provider: provider.into(), content: vec![message] };
        Ok(TurnReply { message: Message::assistant(blocks, Some(native)), stop, usage: self.usage })
    }
}
