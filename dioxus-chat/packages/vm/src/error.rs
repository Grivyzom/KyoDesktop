//! Tipos de error del motor de virtualización.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, VmError>;

#[derive(Debug, Error)]
pub enum VmError {
    #[error("E/S: {0}")]
    Io(#[from] std::io::Error),

    #[error("configuración inválida: {0}")]
    Config(String),

    #[error("QEMU: {0}")]
    Qemu(String),

    #[error("QMP: {0}")]
    Qmp(String),

    #[error("tiempo de espera agotado: {0}")]
    Timeout(&'static str),

    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("cloud-init: {0}")]
    CloudInit(String),

    #[error("operación no soportada: {0}")]
    Unsupported(&'static str),
}
