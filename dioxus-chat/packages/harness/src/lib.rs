//! Núcleo de agente (harness) de Kyo Desktop. No depende de la UI.
//!
//! - [`agent`]: bucle modelo → herramientas → modelo, con cancelación.
//! - [`provider`]: contrato con el modelo; [`claude`], [`openai`] y [`chat_completions`] (Gemini, NEAR AI y compatibles) lo implementan.
//! - [`accounts`]: qué proveedores hay y cómo conectarse a ellos con una API key.
//! - [`usage`]: tokens y coste de cada petición.
//! - [`tools`]: contrato de herramienta, registro y herramientas locales; [`mcp`] añade las remotas.
//! - [`credentials`]: datos de acceso que el usuario da a la app sin que los vea el modelo.
//! - [`permission`]: qué se ejecuta solo y qué necesita el visto bueno del usuario.
//!   En modo automático decide `review`, un revisor aparte.
//! - [`session`]: transcripción en disco, solo de adición.

pub mod accounts;
pub mod agent;
pub mod claude;
pub mod credentials;
mod http;
pub mod mcp;
pub mod chat_completions;
pub mod message;
pub mod openai;
pub mod permission;
pub mod provider;
mod review;
pub mod session;
pub mod tools;
pub mod usage;
pub mod workspace;

pub use accounts::{ProviderAccount, ProviderKind};
pub use agent::{Agent, AgentError, AgentEvent, AgentOptions, StopCause};
pub use credentials::{CredentialKind, CredentialPrompter, CredentialRequest, Credentials, Secret};
pub use message::{Block, Message, Role};
pub use permission::{ApprovalRequest, Approver, Decision, ModeSwitch, PermissionMode, Risk};
pub use provider::{Provider, ProviderError, SearchAnswer, Source, StreamChunk, TurnReply, TurnRequest, TurnStop, Usage};
pub use session::{Session, SessionSummary};
pub use tools::{Tool, ToolContext, ToolOutput, ToolRegistry, ToolSpec};
pub use workspace::Workspace;

pub use tokio_util::sync::CancellationToken;
