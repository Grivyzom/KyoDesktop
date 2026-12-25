//! Núcleo de agente (harness) de Kyo Desktop. No depende de la UI.
//!
//! - [`agent`]: bucle modelo → herramientas → modelo, con cancelación.
//! - [`provider`]: contrato con el modelo; [`claude`] es la implementación incluida.
//! - [`tools`]: contrato de herramienta, registro y herramientas locales; [`mcp`] añade las remotas.
//! - [`permission`]: qué se ejecuta solo y qué necesita el visto bueno del usuario.
//! - [`session`]: transcripción en disco, solo de adición.

pub mod agent;
pub mod claude;
pub mod mcp;
pub mod message;
pub mod permission;
pub mod provider;
pub mod session;
pub mod tools;
pub mod workspace;

pub use agent::{Agent, AgentError, AgentEvent, AgentOptions, StopCause};
pub use message::{Block, Message, Role};
pub use permission::{ApprovalRequest, Approver, Decision, PermissionMode, Risk};
pub use provider::{Provider, ProviderError, StreamChunk, TurnReply, TurnRequest, TurnStop, Usage};
pub use session::{Session, SessionSummary};
pub use tools::{Tool, ToolContext, ToolOutput, ToolRegistry, ToolSpec};
pub use workspace::Workspace;

pub use tokio_util::sync::CancellationToken;
