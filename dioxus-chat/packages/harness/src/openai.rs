//! Proveedor OpenAI (Responses API). Los modelos recientes solo admiten herramientas por esta vía.

use crate::http;
use crate::message::{Block, Message, NativeContent, Role};
use crate::provider::{Provider, ProviderError, SearchAnswer, StreamChunk, TurnReply, TurnRequest, TurnStop, Usage, SEARCH_SYSTEM};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Value};

const PROVIDER_ID: &str = "openai";

pub struct OpenAi {
    base_url: String,
    key: String,
    model: String,
}

impl OpenAi {
    pub fn new(base_url: impl Into<String>, key: impl Into<String>, model: impl Into<String>) -> Self {
        Self { base_url: base_url.into(), key: key.into(), model: model.into() }
    }

    fn body(&self, request: &TurnRequest<'_>) -> Value {
        let mut body = json!({
            "model": self.model,
            "instructions": request.system,
            "input": request.messages.iter().flat_map(to_items).collect::<Vec<_>>(),
            "stream": true,
            // La conversación vive en el equipo del usuario: se reenvía entera en cada turno.
            "store": false,
        });
        if !request.tools.is_empty() {
            body["tools"] = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                        // El modo estricto obligaría a declarar obligatorios los campos opcionales.
                        "strict": false,
                    })
                })
                .collect();
        }
        body
    }
}

#[async_trait]
impl Provider for OpenAi {
    fn id(&self) -> &str {
        PROVIDER_ID
    }
    fn model(&self) -> &str {
        &self.model
    }

    async fn turn(
        &self,
        request: TurnRequest<'_>,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<TurnReply, ProviderError> {
        let http_request = http::client()
            .post(format!("{}/responses", self.base_url))
            .bearer_auth(&self.key)
            .json(&self.body(&request));
        let mut events = http::events(http::send(http_request).await?);
        let mut items = Vec::new();
        while let Some(event) = events.next().await {
            let mut event = event?;
            match event["type"].as_str().unwrap_or_default() {
                "response.output_text.delta" => {
                    if let Some(t) = event["delta"].as_str() {
                        on_chunk(StreamChunk::Text(t.into()));
                    }
                }
                "response.output_item.done" => items.push(event["item"].take()),
                "response.completed" | "response.incomplete" => return Ok(finish(event["response"].take(), items)),
                "response.failed" => return Err(failure(&event["response"])),
                "error" => return Err(failure(&event)),
                _ => {}
            }
        }
        Err(ProviderError::Other("Se cortó la respuesta antes de terminar".into()))
    }

    fn can_search(&self) -> bool {
        true
    }

    async fn search(&self, query: &str) -> Result<SearchAnswer, ProviderError> {
        let request = http::client().post(format!("{}/responses", self.base_url)).bearer_auth(&self.key).json(&json!({
            "model": self.model,
            "instructions": SEARCH_SYSTEM,
            "input": query,
            "tools": [{ "type": "web_search" }],
            "store": false,
        }));
        let response = http::json(http::send(request).await?).await?;
        if response["status"] == "failed" {
            return Err(failure(&response));
        }
        let mut answer = http::cited_answer(&response["output"], "message", "output_text");
        answer.usage = usage(&response["usage"]);
        // Abrir una página o buscar dentro de ella no se cobra como búsqueda.
        let searched = |i: &&Value| {
            i["type"] == "web_search_call" && i["action"]["type"].as_str().is_none_or(|t| t == "search")
        };
        answer.usage.searches = response["output"].as_array().into_iter().flatten().filter(searched).count() as u64;
        Ok(answer)
    }
}

/// `input_tokens` incluye lo leído de la caché y lo guardado en ella.
fn usage(usage: &Value) -> Usage {
    let count = |v: &Value| v.as_u64().unwrap_or(0);
    let details = &usage["input_tokens_details"];
    let (cached, written) = (count(&details["cached_tokens"]), count(&details["cache_write_tokens"]));
    Usage {
        input_tokens: count(&usage["input_tokens"]).saturating_sub(cached + written),
        cached_input_tokens: cached,
        cache_write_tokens: written,
        output_tokens: count(&usage["output_tokens"]),
        ..Default::default()
    }
}

fn failure(value: &Value) -> ProviderError {
    ProviderError::Other(http::error_message(value).unwrap_or_else(|| "OpenAI no pudo responder".into()))
}

fn finish(mut response: Value, streamed: Vec<Value>) -> TurnReply {
    let output = match response["output"].take() {
        Value::Array(items) if !items.is_empty() => items,
        _ => streamed,
    };
    let mut blocks = Vec::new();
    let mut refused = false;
    for item in &output {
        match item["type"].as_str().unwrap_or_default() {
            "message" => {
                for part in item["content"].as_array().into_iter().flatten() {
                    refused |= part["type"] == "refusal";
                    if let Some(text) = part["text"].as_str().filter(|t| !t.is_empty()) {
                        blocks.push(Block::Text { text: text.into() });
                    }
                }
            }
            "function_call" => blocks.push(Block::ToolUse {
                id: item["call_id"].as_str().unwrap_or_default().into(),
                name: item["name"].as_str().unwrap_or_default().into(),
                input: http::arguments(item["arguments"].as_str().unwrap_or_default()),
            }),
            _ => {}
        }
    }
    let stop = match response["incomplete_details"]["reason"].as_str() {
        Some("max_output_tokens") => TurnStop::MaxTokens,
        Some("content_filter") => TurnStop::Refusal,
        Some(other) => TurnStop::Other(other.into()),
        None if response["status"] == "incomplete" => TurnStop::Other("respuesta incompleta".into()),
        None if refused => TurnStop::Refusal,
        None if blocks.iter().any(|b| matches!(b, Block::ToolUse { .. })) => TurnStop::ToolUse,
        None => TurnStop::EndTurn,
    };
    let usage = usage(&response["usage"]);
    let native = NativeContent { provider: PROVIDER_ID.into(), content: replayable(output) };
    TurnReply { message: Message::assistant(blocks, Some(native)), stop, usage }
}

/// Sin almacenamiento en OpenAI, un razonamiento sin contenido cifrado no se puede reenviar, y los
/// elementos que lo acompañaban solo se aceptan sin su identificador.
fn replayable(mut output: Vec<Value>) -> Vec<Value> {
    let lost = |i: &Value| i["type"] == "reasoning" && !i["encrypted_content"].is_string();
    if output.iter().any(lost) {
        output.retain(|i| !lost(i));
        for item in output.iter_mut().filter(|i| i["type"] != "reasoning") {
            if let Some(map) = item.as_object_mut() {
                map.remove("id");
            }
        }
    }
    output
}

fn to_items(message: &Message) -> Vec<Value> {
    if let Some(n) = message.native.as_ref().filter(|n| n.provider == PROVIDER_ID) {
        return n.content.clone();
    }
    let role = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    message
        .blocks
        .iter()
        .map(|b| match b {
            Block::Text { text } => json!({ "role": role, "content": text }),
            Block::ToolUse { id, name, input } => json!({
                "type": "function_call", "call_id": id, "name": name, "arguments": input.to_string(),
            }),
            Block::ToolResult { tool_use_id, content, is_error } => json!({
                "type": "function_call_output",
                "call_id": tool_use_id,
                "output": http::tool_output(content, *is_error),
            }),
        })
        .collect()
}
