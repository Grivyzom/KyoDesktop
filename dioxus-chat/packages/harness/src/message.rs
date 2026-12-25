//! Mensajes neutrales respecto al proveedor.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text { text: String },
    ToolUse { id: String, name: String, input: Value },
    ToolResult { tool_use_id: String, content: String, is_error: bool },
}

/// Contenido tal cual lo devolvió un proveedor. Se le reenvía sin tocar, porque puede llevar
/// bloques (p. ej. razonamiento firmado) que dejan de ser válidos si se modifican.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeContent {
    pub provider: String,
    pub content: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<Block>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeContent>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, blocks: vec![Block::Text { text: text.into() }], native: None }
    }

    pub fn tool_results(blocks: Vec<Block>) -> Self {
        Self { role: Role::User, blocks, native: None }
    }

    pub fn assistant(blocks: Vec<Block>, native: Option<NativeContent>) -> Self {
        Self { role: Role::Assistant, blocks, native }
    }

    pub fn text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// `(id, nombre, entrada)` de cada herramienta pedida en el mensaje.
    pub fn tool_uses(&self) -> impl Iterator<Item = (&str, &str, &Value)> {
        self.blocks.iter().filter_map(|b| match b {
            Block::ToolUse { id, name, input } => Some((id.as_str(), name.as_str(), input)),
            _ => None,
        })
    }
}
