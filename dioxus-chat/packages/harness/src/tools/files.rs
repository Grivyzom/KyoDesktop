use super::{parse, text, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::permission::Risk;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_LINES: usize = 2000;

fn path_risk(input: &Value, ctx: &ToolContext, normal: Risk) -> Risk {
    match ctx.workspace.resolve(text(input, "path")) {
        Ok(p) if !ctx.workspace.is_sensitive(&p) => normal,
        // Fuera de la carpeta `run` lo rechazará de todos modos.
        _ => Risk::Sensitive,
    }
}

async fn read_text(path: &std::path::Path) -> Result<String, String> {
    let meta = tokio::fs::metadata(path).await.map_err(|e| format!("No se pudo abrir: {e}"))?;
    if meta.is_dir() {
        return Err("Es una carpeta; usa list_files".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("Archivo demasiado grande ({} bytes); usa search_text", meta.len()));
    }
    let bytes = tokio::fs::read(path).await.map_err(|e| format!("No se pudo leer: {e}"))?;
    String::from_utf8(bytes).map_err(|_| "No es un archivo de texto UTF-8".into())
}

/// Escribe en un temporal y renombra: un corte no deja el archivo a medias.
async fn write_text(path: &std::path::Path, content: &str) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("No se pudo escribir: {e}");
    let dir = path.parent().ok_or("Ruta no válida")?;
    tokio::fs::create_dir_all(dir).await.map_err(fail)?;
    let name = path.file_name().ok_or("Ruta no válida")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.kyo-tmp"));
    let result = async {
        tokio::fs::write(&tmp, content).await?;
        if let Ok(meta) = tokio::fs::metadata(path).await {
            tokio::fs::set_permissions(&tmp, meta.permissions()).await?;
        }
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result.map_err(fail)
}

pub struct ReadFile;

#[derive(Deserialize)]
struct ReadInput {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Lee un archivo de texto de la carpeta de trabajo. Devuelve las líneas numeradas \
                (número, tabulador, texto); el número no forma parte del archivo. Lee 2000 líneas salvo \
                que se indique `limit`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Ruta relativa a la carpeta de trabajo" },
                    "offset": { "type": "integer", "description": "Primera línea, desde 1" },
                    "limit": { "type": "integer", "description": "Número máximo de líneas" }
                },
                "required": ["path"]
            }),
        }
    }
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk {
        path_risk(input, ctx, Risk::Read)
    }
    fn summary(&self, input: &Value) -> String {
        format!("Leer {}", text(input, "path"))
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        async {
            let input: ReadInput = parse(input)?;
            let path = ctx.workspace.resolve(&input.path)?;
            let content = read_text(&path).await?;
            ctx.mark_seen(&path, content.as_bytes());
            let total = content.lines().count();
            if total == 0 {
                return Ok("(archivo vacío)".to_string());
            }
            let start = input.offset.unwrap_or(1).max(1);
            if start > total {
                return Err(format!("El archivo solo tiene {total} líneas"));
            }
            let limit = input.limit.unwrap_or(DEFAULT_LINES).max(1);
            let mut out = String::new();
            let mut last = start - 1;
            for (i, line) in content.lines().enumerate().skip(start - 1).take(limit) {
                // Corta por líneas enteras, para poder seguir con `offset`.
                if !out.is_empty() && out.len() + line.len() > super::MAX_OUTPUT_CHARS - 200 {
                    break;
                }
                out.push_str(&format!("{}\t{line}\n", i + 1));
                last = i + 1;
            }
            if last < total {
                out.push_str(&format!("[quedan {} líneas; sigue con offset={}]", total - last, last + 1));
            }
            Ok(out)
        }
        .await
        .into()
    }
}

pub struct WriteFile;

#[derive(Deserialize)]
struct WriteInput {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description: "Crea un archivo o reemplaza todo su contenido. Si ya existe, hay que haberlo \
                leído antes. Para cambios parciales usa edit_file."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Ruta relativa a la carpeta de trabajo" },
                    "content": { "type": "string", "description": "Contenido completo" }
                },
                "required": ["path", "content"]
            }),
        }
    }
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk {
        path_risk(input, ctx, Risk::Write)
    }
    fn summary(&self, input: &Value) -> String {
        format!("Escribir {}", text(input, "path"))
    }
    fn grant_key(&self, input: &Value, ctx: &ToolContext) -> String {
        file_grant(input, ctx)
    }
    fn grant_covers(&self, input: &Value) -> String {
        format!("cambiar {}", text(input, "path"))
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        async {
            let input: WriteInput = parse(input)?;
            let path = ctx.workspace.resolve(&input.path)?;
            if path.exists() {
                let current = tokio::fs::read(&path).await.map_err(|e| format!("No se pudo leer: {e}"))?;
                ctx.check_seen(&path, &current)?;
            }
            write_text(&path, &input.content).await?;
            ctx.mark_seen(&path, input.content.as_bytes());
            Ok(format!("Guardado {} ({} líneas)", input.path, input.content.lines().count()))
        }
        .await
        .into()
    }
}

/// «Permitir en esta sesión» cubre las siguientes ediciones del mismo archivo.
fn file_grant(input: &Value, ctx: &ToolContext) -> String {
    match ctx.workspace.resolve(text(input, "path")) {
        Ok(p) => format!("file:{}", ctx.workspace.relative(&p)),
        Err(_) => format!("file:{input}"),
    }
}

pub struct EditFile;

#[derive(Deserialize)]
struct EditInput {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[async_trait]
impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Sustituye un fragmento exacto de un archivo ya leído. `old_text` debe aparecer \
                una sola vez, salvo con `replace_all`; incluye contexto suficiente para que sea único."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Ruta relativa a la carpeta de trabajo" },
                    "old_text": { "type": "string", "description": "Texto actual, sin números de línea" },
                    "new_text": { "type": "string", "description": "Texto nuevo" },
                    "replace_all": { "type": "boolean", "description": "Sustituir todas las apariciones" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        }
    }
    fn risk(&self, input: &Value, ctx: &ToolContext) -> Risk {
        path_risk(input, ctx, Risk::Write)
    }
    fn summary(&self, input: &Value) -> String {
        format!("Editar {}", text(input, "path"))
    }
    fn grant_key(&self, input: &Value, ctx: &ToolContext) -> String {
        file_grant(input, ctx)
    }
    fn grant_covers(&self, input: &Value) -> String {
        format!("cambiar {}", text(input, "path"))
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        async {
            let input: EditInput = parse(input)?;
            if input.old_text.is_empty() {
                return Err("`old_text` está vacío; usa write_file para crear archivos".into());
            }
            let path = ctx.workspace.resolve(&input.path)?;
            let content = read_text(&path).await?;
            ctx.check_seen(&path, content.as_bytes())?;
            // read_file muestra las líneas sin `\r`: en archivos CRLF se compara y escribe con CRLF.
            let crlf = content.contains("\r\n");
            let adapt = |s: &str| {
                if crlf { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s.to_string() }
            };
            let (old, new) = (adapt(&input.old_text), adapt(&input.new_text));
            let count = content.matches(&old).count();
            match count {
                0 => return Err("No se encontró `old_text` en el archivo".into()),
                1 => {}
                n if !input.replace_all => {
                    return Err(format!("`old_text` aparece {n} veces; añade contexto o usa replace_all"))
                }
                _ => {}
            }
            let updated = content.replace(&old, &new);
            write_text(&path, &updated).await?;
            ctx.mark_seen(&path, updated.as_bytes());
            Ok(format!("Editado {} ({count} cambio(s))", input.path))
        }
        .await
        .into()
    }
}
