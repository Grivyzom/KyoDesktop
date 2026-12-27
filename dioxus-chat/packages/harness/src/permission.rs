//! Política de permisos: decide si una herramienta corre sola, se pregunta o se bloquea.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Risk {
    /// Solo lee dentro de la carpeta de trabajo (o datos propios marcados como lectura).
    Read,
    /// Lee archivos normales, pero en una carpeta que el usuario no eligió.
    ReadPrivate,
    /// Modifica archivos normales de la carpeta de trabajo.
    Write,
    /// Ejecuta comandos o cambia datos fuera del equipo.
    Execute,
    /// Toca secretos o archivos que pueden ejecutar código (`.env`, `.git`, …).
    Sensitive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Solo lectura: todo lo demás se rechaza sin preguntar.
    Plan,
    /// Pregunta antes de escribir o ejecutar.
    #[default]
    Ask,
    /// Escribe archivos normales sin preguntar; sigue preguntando por comandos.
    AcceptEdits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Ask,
    Deny,
}

pub fn evaluate(mode: PermissionMode, risk: Risk) -> Verdict {
    match (mode, risk) {
        (_, Risk::Read) => Verdict::Allow,
        (_, Risk::ReadPrivate) => Verdict::Ask,
        (PermissionMode::Plan, _) => Verdict::Deny,
        (PermissionMode::AcceptEdits, Risk::Write) => Verdict::Allow,
        _ => Verdict::Ask,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalRequest {
    pub tool_use_id: String,
    pub tool: String,
    pub risk: Risk,
    /// Lo que se va a hacer, legible para una persona.
    pub summary: String,
    pub input: Value,
    /// Qué abarca «permitir en esta sesión», legible para una persona.
    pub grant_covers: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Permite esta misma acción durante el resto de la sesión.
    AllowForSession,
    Deny,
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: ApprovalRequest) -> Decision;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        use PermissionMode::*;
        for mode in [Plan, Ask, AcceptEdits] {
            assert_eq!(evaluate(mode, Risk::Read), Verdict::Allow);
        }
        for risk in [Risk::Write, Risk::Execute, Risk::Sensitive] {
            assert_eq!(evaluate(Plan, risk), Verdict::Deny);
            assert_eq!(evaluate(Ask, risk), Verdict::Ask);
        }
        assert_eq!(evaluate(Plan, Risk::ReadPrivate), Verdict::Ask);
        assert_eq!(evaluate(AcceptEdits, Risk::ReadPrivate), Verdict::Ask);
        assert_eq!(evaluate(AcceptEdits, Risk::Write), Verdict::Allow);
        assert_eq!(evaluate(AcceptEdits, Risk::Execute), Verdict::Ask);
        assert_eq!(evaluate(AcceptEdits, Risk::Sensitive), Verdict::Ask);
    }
}
