//! Contrato entre el bucle y un modelo. Para añadir otro modelo basta con implementar [`Provider`].

use crate::message::Message;
use crate::tools::ToolSpec;
use async_trait::async_trait;

pub struct TurnRequest<'a> {
    /// Debe ser idéntico en todos los turnos de una sesión.
    pub system: &'a str,
    /// Debe ser idéntica (contenido y orden) en todos los turnos de una sesión.
    pub tools: &'a [ToolSpec],
    pub messages: &'a [Message],
}

#[derive(Clone, Debug, PartialEq)]
pub enum StreamChunk {
    Text(String),
    /// Nota breve de avance que el modelo escribe entre herramientas.
    Progress(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnStop {
    EndTurn,
    ToolUse,
    /// El proveedor pausó el turno: hay que reenviar la conversación tal cual para continuar.
    Pause,
    MaxTokens,
    Refusal,
    Other(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, o: Self) {
        self.input_tokens += o.input_tokens;
        self.cached_input_tokens += o.cached_input_tokens;
        self.output_tokens += o.output_tokens;
    }
}

pub struct TurnReply {
    pub message: Message,
    pub stop: TurnStop,
    pub usage: Usage,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("Credenciales ausentes o no válidas: {0}")]
    Auth(String),
    #[error("Límite de uso alcanzado: {0}")]
    RateLimit(String),
    #[error("{0}")]
    Other(String),
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Identificador estable; marca de quién es el contenido nativo de un mensaje.
    fn id(&self) -> &str;
    fn model(&self) -> &str;
    /// Ejecuta un turno y emite el texto según llega. Soltar el futuro cancela la petición.
    async fn turn(
        &self,
        request: TurnRequest<'_>,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<TurnReply, ProviderError>;
}
