//! Análisis estático de código y de binarios. Solo lee: nunca ejecuta lo que analiza.

mod code;
mod disasm;
mod image;
mod inspect;

use super::search::{base_risk, blocking};
use super::{text, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::permission::Risk;
use crate::workspace::Workspace;
use async_trait::async_trait;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;

/// Herramienta de solo lectura que trabaja sobre `path` en un hilo aparte.
struct Analysis {
    name: &'static str,
    description: &'static str,
    schema: fn() -> Value,
    summary: fn(&Value) -> String,
    run: fn(Value, &Workspace, &AtomicBool) -> Result<String, String>,
}

#[async_trait]
impl Tool for Analysis {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: self.description.into(),
            input_schema: (self.schema)(),
        }
    }
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk {
        base_risk(input, ctx)
    }
    fn summary(&self, input: &Value) -> String {
        (self.summary)(input)
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let (ws, run) = (ctx.workspace.clone(), self.run);
        blocking(move |stop| run(input, &ws, stop)).await
    }
}

/// Análisis de código fuente y de software compilado.
pub fn analysis_tools() -> Vec<Arc<dyn Tool>> {
    [code::OVERVIEW, code::OUTLINE, inspect::INSPECT, inspect::STRINGS, inspect::SYMBOLS, inspect::BYTES, disasm::DISASSEMBLE, disasm::XREFS]
        .into_iter()
        .map(|t| Arc::new(t) as Arc<dyn Tool>)
        .collect()
}

fn read_binary(path: &Path) -> Result<Vec<u8>, String> {
    let meta = path.metadata().map_err(|e| format!("No se pudo abrir: {e}"))?;
    if meta.is_dir() {
        return Err("Es una carpeta; indica un archivo".into());
    }
    if meta.len() > MAX_BINARY_BYTES {
        return Err(format!("Archivo demasiado grande ({} bytes; máximo {MAX_BINARY_BYTES})", meta.len()));
    }
    std::fs::read(path).map_err(|e| format!("No se pudo leer: {e}"))
}

/// Acepta `0x…` o decimal.
fn number(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(&hex.replace('_', ""), 16).ok(),
        None => s.parse().ok(),
    }
}

fn pattern(p: Option<&str>) -> Result<Option<regex::Regex>, String> {
    p.filter(|p| !p.is_empty())
        .map(|p| regex::RegexBuilder::new(p).case_insensitive(true).build())
        .transpose()
        .map_err(|e| format!("Expresión regular no válida: {e}"))
}

fn on_path(verb: &str, input: &Value) -> String {
    let path = text(input, "path");
    format!("{verb} {}", if path.is_empty() { "la carpeta" } else { path })
}
