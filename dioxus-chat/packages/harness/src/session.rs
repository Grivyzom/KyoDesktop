//! Sesión en disco: un archivo JSONL de solo adición (cabecera + un mensaje por línea).

use crate::accounts::ProviderKind;
use crate::message::{Block, Message, Role};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionHeader {
    pub id: String,
    pub workspace: String,
    /// Con quién se creó: el historial guarda contenido que solo entiende ese proveedor.
    #[serde(default)]
    pub provider: ProviderKind,
    pub model: String,
    /// Se guarda para reanudar con el mismo prompt aunque cambien los archivos del proyecto.
    pub system: String,
    /// Segundos Unix.
    pub created_at: u64,
}

#[derive(Debug)]
pub struct Session {
    pub header: SessionHeader,
    messages: Vec<Message>,
    /// `None`: sesión solo en memoria.
    path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionSummary {
    pub path: PathBuf,
    pub title: String,
    pub workspace: String,
    pub created_at: u64,
}

impl Session {
    pub fn in_memory(system: impl Into<String>) -> Self {
        let header = SessionHeader {
            id: String::new(),
            workspace: String::new(),
            provider: ProviderKind::default(),
            model: String::new(),
            system: system.into(),
            created_at: 0,
        };
        Self { header, messages: Vec::new(), path: None }
    }

    /// El archivo se crea al añadir el primer mensaje.
    pub fn create(dir: &Path, workspace: &str, provider: ProviderKind, model: &str, system: String) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let id = format!("{}-{}", now.as_millis(), std::process::id());
        Self {
            path: Some(dir.join(format!("{id}.jsonl"))),
            header: SessionHeader {
                id,
                workspace: workspace.into(),
                provider,
                model: model.into(),
                system,
                created_at: now.as_secs(),
            },
            messages: Vec::new(),
        }
    }

    /// Carga una sesión. Una última línea a medio escribir se descarta, y las herramientas que
    /// quedaron sin resultado (la app se cerró) se marcan como interrumpidas.
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut lines = raw.lines();
        let header = lines
            .next()
            .and_then(|l| serde_json::from_str(l).ok())
            .ok_or("La sesión no tiene una cabecera válida")?;
        let lines: Vec<&str> = lines.collect();
        let mut messages: Vec<Message> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            match serde_json::from_str(line) {
                Ok(m) => messages.push(m),
                Err(_) if i + 1 == lines.len() => break,
                Err(e) => return Err(format!("Sesión dañada en la línea {}: {e}", i + 2)),
            }
        }
        let mut session = Self { header, messages, path: Some(path.to_path_buf()) };
        if session.messages.len() < lines.len() || !raw.ends_with('\n') {
            session.rewrite()?;
        }
        let pending: Vec<Block> = match session.messages.last() {
            Some(m) if m.role == Role::Assistant => m
                .tool_uses()
                .map(|(id, _, _)| Block::ToolResult {
                    tool_use_id: id.into(),
                    content: "Interrumpida: la aplicación se cerró antes de terminar. Puede haberse \
                              ejecutado en parte; comprueba el estado antes de repetirla."
                        .into(),
                    is_error: true,
                })
                .collect(),
            _ => Vec::new(),
        };
        if !pending.is_empty() {
            session.push(Message::tool_results(pending))?;
        }
        Ok(session)
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn push(&mut self, message: Message) -> Result<(), String> {
        if let Some(path) = &self.path {
            let mut out = String::new();
            if self.messages.is_empty() {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                }
                out = line(&self.header)?;
            }
            out.push_str(&line(&message)?);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| f.write_all(out.as_bytes()))
                .map_err(|e| format!("No se pudo guardar la sesión: {e}"))?;
        }
        self.messages.push(message);
        Ok(())
    }

    /// Deja solo los primeros `len` mensajes, también en disco. Una sesión vacía no conserva archivo.
    pub fn truncate(&mut self, len: usize) -> Result<(), String> {
        if len >= self.messages.len() {
            return Ok(());
        }
        let removed = self.messages.split_off(len);
        let saved = match &self.path {
            Some(path) if self.messages.is_empty() => {
                std::fs::remove_file(path).map_err(|e| format!("No se pudo borrar la sesión: {e}"))
            }
            _ => self.rewrite(),
        };
        if saved.is_err() {
            self.messages.extend(removed);
        }
        saved
    }

    fn rewrite(&self) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let mut out = line(&self.header)?;
        for m in &self.messages {
            out.push_str(&line(m)?);
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, out)
            .and_then(|_| std::fs::rename(&tmp, path))
            .map_err(|e| format!("No se pudo reescribir la sesión: {e}"))
    }

    /// Sesiones guardadas, de la más reciente a la más antigua.
    pub fn list(dir: &Path) -> Vec<SessionSummary> {
        use std::io::{BufRead, BufReader};
        let mut out: Vec<SessionSummary> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .filter_map(|path| {
                let mut lines = BufReader::new(std::fs::File::open(&path).ok()?).lines();
                let header: SessionHeader = serde_json::from_str(&lines.next()?.ok()?).ok()?;
                let first: Message = serde_json::from_str(&lines.next()?.ok()?).ok()?;
                let title = first.text().lines().next().unwrap_or("").chars().take(80).collect();
                Some(SessionSummary {
                    path,
                    title,
                    workspace: header.workspace,
                    created_at: header.created_at,
                })
            })
            .collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        out
    }
}

fn line(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map(|s| s + "\n").map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::tests::TempDir;
    use serde_json::json;

    #[test]
    fn truncating_also_changes_the_file() {
        let dir = TempDir::new();
        let mut s = Session::create(&dir.0, "C:/x", ProviderKind::OpenAi, "m", "sistema".into());
        for text in ["uno", "dos", "tres"] {
            s.push(Message::user(text)).unwrap();
        }
        let path = s.path().unwrap().to_path_buf();
        s.truncate(9).unwrap();
        s.truncate(1).unwrap();
        s.push(Message::user("otro")).unwrap();
        let texts: Vec<String> = Session::load(&path).unwrap().messages().iter().map(Message::text).collect();
        assert_eq!(texts, ["uno", "otro"]);
        s.truncate(0).unwrap();
        assert!(!path.exists());
        s.push(Message::user("de nuevo")).unwrap();
        assert_eq!(Session::load(&path).unwrap().messages().len(), 1);
    }

    #[test]
    fn repairs_an_interrupted_session() {
        let dir = TempDir::new();
        let mut s = Session::create(&dir.0, "C:/x", ProviderKind::OpenAi, "m", "sistema".into());
        s.push(Message::user("hola")).unwrap();
        let call = Block::ToolUse { id: "t1".into(), name: "read_file".into(), input: json!({}) };
        s.push(Message::assistant(vec![call], None)).unwrap();
        let path = s.path().unwrap().to_path_buf();
        // Simula un corte a mitad de escritura.
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"role\":\"us").unwrap();
        drop(f);

        let loaded = Session::load(&path).unwrap();
        assert_eq!(loaded.header.system, "sistema");
        assert_eq!(loaded.header.provider, ProviderKind::OpenAi);
        assert_eq!(loaded.messages().len(), 3);
        assert!(matches!(&loaded.messages()[2].blocks[0],
            Block::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "t1"));
        // La reparación queda guardada y no se repite.
        assert_eq!(Session::load(&path).unwrap().messages().len(), 3);
        assert_eq!(Session::list(&dir.0)[0].title, "hola");
    }
}
