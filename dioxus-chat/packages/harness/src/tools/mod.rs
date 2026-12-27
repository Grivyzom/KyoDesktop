//! Contrato de herramienta y registro.

mod analysis;
mod browser;
mod command;
#[cfg(windows)]
mod computer;
mod files;
mod search;
mod web;
mod web_search;

pub use analysis::analysis_tools;
pub use browser::browser_tools;
pub use command::{kill_running_commands, RunCommand};
pub use files::{EditFile, ReadFile, WriteFile};
pub use search::{ListFiles, SearchText};
pub use web::web_tools;
pub use web_search::{sources_in, web_search, WEB_SEARCH};

use crate::permission::Risk;
use crate::workspace::Workspace;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Tope de caracteres que una herramienta devuelve al modelo.
pub const MAX_OUTPUT_CHARS: usize = 40_000;

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema de tipo `object`.
    pub input_schema: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: truncate_middle(&content.into(), MAX_OUTPUT_CHARS), is_error: false }
    }
    pub fn error(content: impl Into<String>) -> Self {
        Self { content: truncate_middle(&content.into(), MAX_OUTPUT_CHARS), is_error: true }
    }
}

impl From<Result<String, String>> for ToolOutput {
    fn from(r: Result<String, String>) -> Self {
        match r {
            Ok(s) => Self::ok(s),
            Err(e) => Self::error(e),
        }
    }
}

pub struct ToolContext {
    pub workspace: Workspace,
    /// Huella de cada archivo tal como el modelo lo vio por última vez.
    seen: Mutex<HashMap<PathBuf, [u8; 32]>>,
}

impl ToolContext {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace, seen: Mutex::default() }
    }

    pub(crate) fn mark_seen(&self, path: &Path, content: &[u8]) {
        self.seen.lock().unwrap().insert(path.to_path_buf(), digest(content));
    }

    /// Impide pisar cambios que el modelo no ha visto.
    pub(crate) fn check_seen(&self, path: &Path, current: &[u8]) -> Result<(), String> {
        match self.seen.lock().unwrap().get(path) {
            None => Err("Lee el archivo con read_file antes de modificarlo".into()),
            Some(h) if *h != digest(current) => {
                Err("El archivo cambió desde que lo leíste; vuelve a leerlo".into())
            }
            Some(_) => Ok(()),
        }
    }
}

fn digest(content: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(content).into()
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// Riesgo de esta llamada concreta. Ante una entrada inválida debe devolver el mayor posible.
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk;
    /// La propia herramienta pide el visto bueno del usuario, así que no se pregunta dos veces.
    /// No la exime del modo Plan.
    fn asks_user(&self) -> bool {
        false
    }
    /// Una línea para mostrar al usuario.
    fn summary(&self, input: &Value) -> String;
    /// Qué cubre «permitir en esta sesión». Por defecto, solo la llamada idéntica.
    fn grant_key(&self, input: &Value, _ctx: &ToolContext) -> String {
        format!("{}:{input}", self.spec().name)
    }
    /// Lo que cubre `grant_key`, para que el usuario sepa qué acepta.
    fn grant_covers(&self, _input: &Value) -> String {
        "esta misma acción".into()
    }
    /// Soltar el futuro debe detener el trabajo en curso.
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput;
}

/// Ordenado por nombre: el orden que ve el modelo no debe variar entre turnos.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// Herramientas locales: archivos, búsqueda, comandos y análisis de código y binarios.
    pub fn local() -> Self {
        let mut r = Self::default();
        r.add(Arc::new(ReadFile));
        r.add(Arc::new(WriteFile));
        r.add(Arc::new(EditFile));
        r.add(Arc::new(ListFiles));
        r.add(Arc::new(SearchText));
        r.add(Arc::new(RunCommand));
        analysis_tools().into_iter().for_each(|t| r.add(t));
        r
    }

    /// Hace que leer también necesite permiso, una vez por sesión. Para cuando la carpeta de trabajo no
    /// la eligió el usuario.
    pub fn ask_before_reading(self) -> Self {
        let wrap = |(name, tool)| (name, Arc::new(AskFirst(tool)) as Arc<dyn Tool>);
        Self { tools: self.tools.into_iter().map(wrap).collect() }
    }

    /// Sustituye a la que tenga el mismo nombre.
    pub fn add(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }
}

struct AskFirst(Arc<dyn Tool>);

#[async_trait]
impl Tool for AskFirst {
    fn spec(&self) -> ToolSpec {
        self.0.spec()
    }
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk {
        match self.0.risk(input, ctx) {
            Risk::Read => Risk::ReadPrivate,
            other => other,
        }
    }
    fn asks_user(&self) -> bool {
        self.0.asks_user()
    }
    fn summary(&self, input: &Value) -> String {
        self.0.summary(input)
    }
    /// Todas las lecturas normales comparten permiso; las sensibles se siguen preguntando una a una.
    fn grant_key(&self, input: &Value, ctx: &ToolContext) -> String {
        match self.0.risk(input, ctx) {
            Risk::Read => "leer".into(),
            _ => self.0.grant_key(input, ctx),
        }
    }
    fn grant_covers(&self, input: &Value) -> String {
        self.0.grant_covers(input)
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        self.0.run(input, ctx).await
    }
}

/// Ratón, teclado y ventanas del equipo. De momento solo en Windows.
pub fn computer_tools() -> Vec<Arc<dyn Tool>> {
    #[cfg(windows)]
    return computer::computer_tools();
    #[cfg(not(windows))]
    Vec::new()
}

/// El nombre de un botón anuncia algo que cuesta dinero, llega a otras personas o no tiene vuelta atrás.
pub(crate) fn consequential(label: &str) -> bool {
    const WORDS: [&str; 44] = [
        "comprar", "compra", "pagar", "pago", "donar", "suscribirse", "suscribirme", "contratar", "transferir", "retirar",
        "enviar", "publicar", "responder", "compartir", "invitar", "eliminar", "borrar", "vaciar", "confirmar",
        "autorizar", "instalar", "desinstalar", "restablecer", "formatear", "buy", "purchase", "pay", "checkout",
        "order", "donate", "subscribe", "transfer", "withdraw", "send", "publish", "post", "reply", "share", "delete",
        "remove", "confirm", "authorize", "install", "uninstall",
    ];
    label.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| WORDS.contains(&w))
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, String> {
    serde_json::from_value(input).map_err(|e| format!("Entrada no válida: {e}"))
}

pub(crate) fn text<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Conserva principio y final, e indica cuánto se omitió.
pub(crate) fn truncate_middle(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let half = max / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s.chars().skip(total - half).collect();
    format!("{head}\n\n[… {} caracteres omitidos …]\n\n{tail}", total - 2 * half)
}
