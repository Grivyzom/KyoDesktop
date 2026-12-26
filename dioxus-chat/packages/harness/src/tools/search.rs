use super::{parse, text, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::permission::Risk;
use crate::workspace::Workspace;
use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const MAX_FILES: usize = 500;
const MAX_MATCHES: usize = 200;
const MAX_SEARCH_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
struct ListInput {
    #[serde(default)]
    path: String,
    glob: Option<String>,
}

#[derive(Deserialize)]
struct SearchInput {
    pattern: String,
    #[serde(default)]
    path: String,
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
}

pub(super) fn matcher(glob: Option<&str>) -> Result<Option<GlobMatcher>, String> {
    let Some(glob) = glob.map(str::trim).filter(|g| !g.is_empty()) else { return Ok(None) };
    // Un patrón sin carpeta vale a cualquier profundidad.
    let glob = if glob.contains('/') { glob.to_string() } else { format!("**/{glob}") };
    GlobBuilder::new(&glob)
        .literal_separator(true)
        .build()
        .map(|g| Some(g.compile_matcher()))
        .map_err(|e| format!("Patrón glob no válido: {e}"))
}

/// Recorre archivos respetando .gitignore, sin seguir enlaces y sin los ocultos ni los sensibles.
pub(super) fn walk<'a>(
    ws: &'a Workspace,
    base: &Path,
    glob: Option<GlobMatcher>,
    stop: &'a AtomicBool,
) -> impl Iterator<Item = (PathBuf, String)> + 'a {
    ignore::WalkBuilder::new(base)
        .require_git(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
        .take_while(|_| !stop.load(Ordering::Relaxed))
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
        .filter(|p| !ws.is_sensitive(p))
        .map(|p| {
            let rel = ws.relative(&p);
            (p, rel)
        })
        .filter(move |(_, rel)| glob.as_ref().is_none_or(|g| g.is_match(rel)))
}

/// Ejecuta un recorrido en un hilo aparte y lo detiene si se suelta el futuro.
pub(super) async fn blocking<F>(f: F) -> ToolOutput
where
    F: FnOnce(&AtomicBool) -> Result<String, String> + Send + 'static,
{
    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopOnDrop(stop.clone());
    match tokio::task::spawn_blocking(move || f(&stop)).await {
        Ok(r) => r.into(),
        Err(e) => ToolOutput::error(format!("Falló la operación: {e}")),
    }
}

/// Listar o buscar dentro de una carpeta sensible pedida de forma explícita sí se pregunta.
pub(super) fn base_risk(input: &Value, ctx: &ToolContext) -> Risk {
    match ctx.workspace.resolve(text(input, "path")) {
        Ok(p) if !ctx.workspace.is_sensitive(&p) => Risk::Read,
        _ => Risk::Sensitive,
    }
}

pub struct ListFiles;

#[async_trait]
impl Tool for ListFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_files".into(),
            description: "Lista archivos de la carpeta de trabajo. Omite los ignorados por git, los \
                ocultos y los que pueden contener secretos."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Subcarpeta; por defecto, toda la carpeta" },
                    "glob": { "type": "string", "description": "Filtro, p. ej. `*.rs` o `src/**/*.ts`" }
                }
            }),
        }
    }
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk {
        base_risk(input, ctx)
    }
    fn summary(&self, input: &Value) -> String {
        format!("Listar {} {}", or_root(text(input, "path")), text(input, "glob")).trim_end().into()
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let ws = ctx.workspace.clone();
        blocking(move |stop| {
            let input: ListInput = parse(input)?;
            let base = ws.resolve(&input.path)?;
            if !base.is_dir() {
                return Err(format!("«{}» no es una carpeta", input.path));
            }
            let mut files: Vec<String> = walk(&ws, &base, matcher(input.glob.as_deref())?, stop)
                .map(|(_, rel)| rel)
                .take(MAX_FILES + 1)
                .collect();
            if files.is_empty() {
                return Ok("Sin resultados".into());
            }
            if files.len() > MAX_FILES {
                files[MAX_FILES] = format!("[hay más de {MAX_FILES}; acota con path o glob]");
            }
            Ok(files.join("\n"))
        })
        .await
    }
}

pub struct SearchText;

#[async_trait]
impl Tool for SearchText {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_text".into(),
            description: "Busca una expresión regular (sintaxis de Rust) en los archivos de la carpeta de \
                trabajo. Devuelve `archivo:línea: texto`. Omite los mismos archivos que list_files."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Expresión regular" },
                    "path": { "type": "string", "description": "Archivo o subcarpeta donde buscar" },
                    "glob": { "type": "string", "description": "Filtro de archivos, p. ej. `*.rs`" },
                    "ignore_case": { "type": "boolean" }
                },
                "required": ["pattern"]
            }),
        }
    }
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk {
        base_risk(input, ctx)
    }
    fn summary(&self, input: &Value) -> String {
        format!("Buscar «{}» en {}", text(input, "pattern"), or_root(text(input, "path")))
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let ws = ctx.workspace.clone();
        blocking(move |stop| {
            let input: SearchInput = parse(input)?;
            let re = regex::RegexBuilder::new(&input.pattern)
                .case_insensitive(input.ignore_case)
                .build()
                .map_err(|e| format!("Expresión regular no válida: {e}"))?;
            let base = ws.resolve(&input.path)?;
            if !base.exists() {
                return Err(format!("No existe «{}»", input.path));
            }
            let mut out = Vec::new();
            'files: for (path, rel) in walk(&ws, &base, matcher(input.glob.as_deref())?, stop) {
                if path.metadata().map_or(true, |m| m.len() > MAX_SEARCH_BYTES) {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(&path) else { continue };
                for (i, line) in content.lines().enumerate().filter(|(_, l)| re.is_match(l)) {
                    if out.len() == MAX_MATCHES {
                        out.push(format!("[más de {MAX_MATCHES} coincidencias; acota la búsqueda]"));
                        break 'files;
                    }
                    let shown: String = line.trim().chars().take(300).collect();
                    out.push(format!("{rel}:{}: {shown}", i + 1));
                }
            }
            Ok(if out.is_empty() { "Sin coincidencias".into() } else { out.join("\n") })
        })
        .await
    }
}

fn or_root(path: &str) -> &str {
    if path.is_empty() { "la carpeta" } else { path }
}
