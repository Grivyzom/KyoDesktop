//! Proveedor Claude (Messages API) con el SDK oficial.

use crate::message::{Block, Message, NativeContent, Role};
use crate::provider::{Provider, ProviderError, SearchAnswer, StreamChunk, TurnReply, TurnRequest, TurnStop, Usage, SEARCH_SYSTEM};
use anthropic::types::beta::messages::{
    BetaCacheControl, BetaContentBlockDelta, BetaContentBlockParam, BetaEffortLevel, BetaFallbacksParam,
    BetaMessage, BetaMessageParam, BetaMessageStreamEvent, BetaOutputConfig, BetaStopReason,
    BetaThinkingBlockBinding, BetaThinkingConfigAdaptive, BetaThinkingDisplayMode,
    BetaThinkingPrefixMismatchBehavior, BetaTool, BetaToolInputSchema, BetaWebSearchTool20250305, MessageCreateParams,
};
use anthropic::{ApiErrorKind, CallError, Client, StreamError};
use async_trait::async_trait;
use serde_json::{json, Value};

pub const DEFAULT_MODEL: &str = "claude-opus-5-6";
const PROVIDER_ID: &str = "claude";
const MAX_TOKENS: i64 = 64_000;
const SEARCH_MAX_TOKENS: i64 = 8_000;

pub struct Claude {
    client: Client,
    model: String,
}

impl Claude {
    /// Usa las credenciales del equipo: `ANTHROPIC_API_KEY` o el inicio de sesión de `ant auth login`.
    pub fn from_env(model: impl Into<String>) -> Result<Self, ProviderError> {
        let client = Client::from_env().map_err(|e| ProviderError::Auth(e.to_string()))?;
        Ok(Self::with_client(client, model))
    }

    pub fn with_key(key: &str, model: impl Into<String>) -> Result<Self, ProviderError> {
        let client = Client::new(key).map_err(|e| ProviderError::Auth(e.to_string()))?;
        Ok(Self::with_client(client, model))
    }

    pub fn with_client(client: Client, model: impl Into<String>) -> Self {
        Self { client, model: model.into() }
    }

    fn params(&self, request: &TurnRequest<'_>) -> Result<MessageCreateParams, ProviderError> {
        let messages: Vec<BetaMessageParam> = request
            .messages
            .iter()
            .map(|m| BetaMessageParam::try_from(to_wire(m)))
            .collect::<Result<_, _>>()
            .map_err(|e| ProviderError::Other(format!("Mensaje no válido: {e}")))?;

        let thinking = BetaThinkingConfigAdaptive::new()
            .display(BetaThinkingDisplayMode::Updates)
            // Al reanudar tras actualizar la app o cambiar de cuenta, el razonamiento previo puede
            // dejar de ser válido: se descarta en vez de fallar.
            .block_binding(
                BetaThinkingBlockBinding::new()
                    .prefix_mismatch_behavior(BetaThinkingPrefixMismatchBehavior::DropBlock),
            );

        let mut params = MessageCreateParams::new(self.model.as_str(), messages, MAX_TOKENS)
            .system(request.system)
            .thinking(thinking)
            .output_config(BetaOutputConfig::new().effort(BetaEffortLevel::Medium))
            .cache_control(BetaCacheControl::ephemeral())
            // Si el modelo rechaza la petición, la API la reintenta con otro modelo.
            .fallbacks(BetaFallbacksParam::Default)
            .add_beta("server-side-fallback-2026-07-01")
            .add_beta("thinking-display-updates-2026-08-18")
            .add_beta("thinking-binding-controls-2026-08-01");
        for spec in request.tools {
            let schema = BetaToolInputSchema::try_from(spec.input_schema.clone())
                .map_err(|e| ProviderError::Other(format!("Esquema de {} no válido: {e}", spec.name)))?;
            params = params.add_tool(
                BetaTool::new(&spec.name, schema)
                    .description(spec.description.as_str())
                    .eager_input_streaming(true),
            );
        }
        Ok(params)
    }
}

#[async_trait]
impl Provider for Claude {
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
        let params = self.params(&request)?;
        let mut stream = self
            .client
            .beta()
            .messages()
            .create_stream(params)
            .accumulate()
            .await
            .map_err(call_error)?;
        while let Some(event) = stream.try_next().await.map_err(stream_error)? {
            if let Some(text) = event.text_delta() {
                on_chunk(StreamChunk::Text(text.to_string()));
            } else if let BetaMessageStreamEvent::ContentBlockDelta(e) = &event {
                if let BetaContentBlockDelta::Thinking(d) = &e.delta {
                    if !d.thinking.is_empty() {
                        on_chunk(StreamChunk::Progress(d.thinking.clone()));
                    }
                }
            }
        }
        let message = stream.final_message().await.map_err(stream_error)?;
        Ok(from_wire(message))
    }

    fn can_search(&self) -> bool {
        true
    }

    async fn search(&self, query: &str) -> Result<SearchAnswer, ProviderError> {
        let mut history = vec![json!({ "role": "user", "content": query })];
        let mut answer = SearchAnswer::default();
        // Una búsqueda larga puede venir en varias partes.
        for _ in 0..4 {
            let messages: Vec<BetaMessageParam> = history
                .iter()
                .cloned()
                .map(BetaMessageParam::try_from)
                .collect::<Result<_, _>>()
                .map_err(|e| ProviderError::Other(format!("Mensaje no válido: {e}")))?;
            let params = MessageCreateParams::new(self.model.as_str(), messages, SEARCH_MAX_TOKENS)
                .system(SEARCH_SYSTEM)
                .add_tool(BetaWebSearchTool20250305::new().max_uses(5));
            let reply = self.client.beta().messages().create(params).await.map_err(call_error)?;
            answer.usage += usage(&json!(reply.usage));
            let content = json!(reply.content);
            add_cited(&mut answer, &content);
            if reply.stop_reason != Some(BetaStopReason::PauseTurn) {
                break;
            }
            history.push(json!({ "role": "assistant", "content": content }));
        }
        Ok(answer)
    }
}

fn add_cited(answer: &mut SearchAnswer, content: &Value) {
    for block in content.as_array().into_iter().flatten().filter(|b| b["type"] == "text") {
        answer.text.push_str(block["text"].as_str().unwrap_or_default());
        for cite in block["citations"].as_array().into_iter().flatten() {
            answer
                .add_source(cite["url"].as_str().unwrap_or_default(), cite["title"].as_str().unwrap_or_default());
        }
    }
}

fn to_wire(message: &Message) -> Value {
    let role = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let content = match &message.native {
        Some(n) if n.provider == PROVIDER_ID => {
            json!(n.content.iter().cloned().map(BetaContentBlockParam::from_raw).collect::<Vec<_>>())
        }
        _ => json!(message.blocks),
    };
    json!({ "role": role, "content": content })
}

fn from_wire(reply: BetaMessage) -> TurnReply {
    let stop = match &reply.stop_reason {
        Some(BetaStopReason::EndTurn | BetaStopReason::StopSequence) => TurnStop::EndTurn,
        Some(BetaStopReason::ToolUse) => TurnStop::ToolUse,
        Some(BetaStopReason::PauseTurn) => TurnStop::Pause,
        Some(BetaStopReason::MaxTokens) => TurnStop::MaxTokens,
        Some(BetaStopReason::Refusal) => TurnStop::Refusal,
        Some(other) => TurnStop::Other(other.as_str().to_string()),
        None => TurnStop::Other("sin motivo de parada".into()),
    };
    let usage = usage(&json!(reply.usage));
    let content = match json!(reply.content) {
        Value::Array(blocks) => clean(blocks),
        _ => Vec::new(),
    };
    let blocks = content
        .iter()
        .filter_map(|b| match b["type"].as_str()? {
            "text" => Some(Block::Text { text: b["text"].as_str()?.to_string() }),
            "tool_use" => Some(Block::ToolUse {
                id: b["id"].as_str()?.to_string(),
                name: b["name"].as_str()?.to_string(),
                input: b["input"].clone(),
            }),
            _ => None,
        })
        .collect();
    let native = NativeContent { provider: PROVIDER_ID.into(), content };
    TurnReply { message: Message::assistant(blocks, Some(native)), stop, usage }
}

fn usage(usage: &Value) -> Usage {
    let count = |v: &Value| v.as_u64().unwrap_or(0);
    Usage {
        input_tokens: count(&usage["input_tokens"]),
        cached_input_tokens: count(&usage["cache_read_input_tokens"]),
        cache_write_tokens: count(&usage["cache_creation_input_tokens"]),
        output_tokens: count(&usage["output_tokens"]),
        searches: count(&usage["server_tool_use"]["web_search_requests"]),
        reported_cost: None,
    }
}

/// Quita lo que la API no acepta de vuelta: textos vacíos y, si otro modelo tomó el relevo, el
/// razonamiento y las llamadas del que rechazó (van antes del último bloque `fallback`).
fn clean(blocks: Vec<Value>) -> Vec<Value> {
    let kind = |b: &Value| b["type"].as_str().unwrap_or_default().to_string();
    let boundary = blocks.iter().rposition(|b| kind(b) == "fallback").unwrap_or(0);
    blocks
        .into_iter()
        .enumerate()
        .filter(|(i, b)| match kind(b).as_str() {
            "text" => b["text"].as_str().is_some_and(|t| !t.is_empty()),
            "fallback" => true,
            _ => *i >= boundary,
        })
        .map(|(_, b)| b)
        .collect()
}

fn call_error(e: CallError) -> ProviderError {
    let text = e.to_string();
    match &e {
        CallError::Api(api) => match api.kind() {
            ApiErrorKind::Authentication | ApiErrorKind::PermissionDenied => ProviderError::Auth(text),
            ApiErrorKind::RateLimit => ProviderError::RateLimit(text),
            _ => ProviderError::Other(text),
        },
        _ => ProviderError::Other(text),
    }
}

fn stream_error(e: StreamError) -> ProviderError {
    ProviderError::Other(format!("Se cortó la respuesta: {e}"))
}
