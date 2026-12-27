//! Cliente MCP (Streamable HTTP) que expone las herramientas de un servidor remoto como [`Tool`].

use crate::permission::Risk;
use crate::tools::{consequential, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const PROTOCOL: &str = "2025-03-26";

/// Entrega un token vigente en cada petición, porque caduca durante sesiones largas.
#[async_trait]
pub trait TokenSource: Send + Sync {
    async fn token(&self) -> Result<String, String>;
}

pub struct McpClient {
    http: reqwest::Client,
    url: String,
    tokens: Arc<dyn TokenSource>,
    session: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl McpClient {
    pub async fn connect(url: impl Into<String>, tokens: Arc<dyn TokenSource>) -> Result<Arc<Self>, String> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            // Un redireccionamiento podría llevar el token a otro servidor.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let client = Arc::new(Self {
            http,
            url: url.into(),
            tokens,
            session: Mutex::default(),
            next_id: AtomicU64::new(1),
        });
        client
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL,
                    "capabilities": {},
                    "clientInfo": { "name": "kyo-desktop", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        client.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await?;
        Ok(client)
    }

    async fn send(&self, body: &Value) -> Result<(String, String), String> {
        let token = self.tokens.token().await?;
        let mut req = self
            .http
            .post(&self.url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        let session = self.session.lock().unwrap().clone();
        if let Some(id) = session {
            req = req.header("Mcp-Session-Id", id);
        }
        let res = req.send().await.map_err(|e| format!("MCP no responde: {e}"))?;
        if !res.status().is_success() {
            return Err(format!("MCP respondió HTTP {}", res.status().as_u16()));
        }
        let header = |n: &str| res.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
        if let Some(id) = header("Mcp-Session-Id") {
            *self.session.lock().unwrap() = Some(id);
        }
        let kind = header("Content-Type").unwrap_or_default();
        let text = res.text().await.map_err(|e| format!("Respuesta MCP incompleta: {e}"))?;
        Ok((kind, text))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let (kind, text) = self.send(&body).await?;
        let mut reply = find_reply(&kind, &text, id).ok_or("Respuesta MCP no válida")?;
        if let Some(e) = reply.get("error") {
            return Err(e["message"].as_str().unwrap_or("error MCP sin detalle").to_string());
        }
        Ok(reply["result"].take())
    }

    /// Herramientas del servidor, con `prefix` delante del nombre para no chocar con las locales.
    pub async fn tools(self: &Arc<Self>, prefix: &str) -> Result<Vec<Arc<dyn Tool>>, String> {
        let mut out: Vec<Arc<dyn Tool>> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({ "cursor": c }));
            let page = self.request("tools/list", params).await?;
            for t in page["tools"].as_array().into_iter().flatten() {
                if let Some(tool) = McpTool::from_listing(self.clone(), prefix, t) {
                    out.push(Arc::new(tool));
                }
            }
            cursor = page["nextCursor"].as_str().filter(|c| !c.is_empty()).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }
}

/// Busca la respuesta con nuestro `id`; en SSE puede venir entre notificaciones.
fn find_reply(content_type: &str, body: &str, id: u64) -> Option<Value> {
    let ours = |v: &Value| v["id"].as_u64() == Some(id);
    if !content_type.starts_with("text/event-stream") {
        return serde_json::from_str(body).ok().filter(ours);
    }
    body.replace("\r\n", "\n")
        .split("\n\n")
        .filter_map(|event| {
            let data: Vec<&str> = event
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|d| d.strip_prefix(' ').unwrap_or(d))
                .collect();
            serde_json::from_str(&data.join("\n")).ok()
        })
        .find(ours)
}

struct McpTool {
    client: Arc<McpClient>,
    remote_name: String,
    spec: ToolSpec,
    read_only: bool,
}

impl McpTool {
    fn from_listing(client: Arc<McpClient>, prefix: &str, t: &Value) -> Option<Self> {
        let remote_name = t["name"].as_str()?.to_string();
        let name = format!("{prefix}{remote_name}");
        let valid = name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !valid {
            return None;
        }
        let mut input_schema = t["inputSchema"].clone();
        if !input_schema.is_object() {
            input_schema = json!({ "type": "object", "properties": {} });
        }
        Some(Self {
            client,
            read_only: t["annotations"]["readOnlyHint"].as_bool() == Some(true),
            spec: ToolSpec {
                name,
                description: t["description"].as_str().unwrap_or_default().to_string(),
                input_schema,
            },
            remote_name,
        })
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    /// Solo corre sola si el servidor la declara de solo lectura.
    fn risk(&self, _: &Value, _: &ToolContext) -> Risk {
        match self.read_only {
            true => Risk::Read,
            // Borrar, compartir, publicar…: se pregunta siempre.
            false if consequential(&self.remote_name) => Risk::Sensitive,
            false => Risk::Execute,
        }
    }
    fn summary(&self, _: &Value) -> String {
        format!("Kyō: {}", self.remote_name)
    }
    async fn run(&self, input: Value, _: &ToolContext) -> ToolOutput {
        let missing: Vec<&str> = self.spec.input_schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|k| input.get(*k).is_none())
            .collect();
        if !missing.is_empty() {
            return ToolOutput::error(format!("Faltan campos obligatorios: {}", missing.join(", ")));
        }
        let params = json!({ "name": self.remote_name, "arguments": input });
        match self.client.request("tools/call", params).await {
            Err(e) => ToolOutput::error(e),
            Ok(result) => {
                let text = result["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| match c["type"].as_str() {
                        Some("text") => c["text"].as_str().unwrap_or_default().to_string(),
                        other => format!("[contenido {} no mostrado]", other.unwrap_or("desconocido")),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let text = if text.is_empty() { "(sin contenido)".into() } else { text };
                if result["isError"].as_bool() == Some(true) {
                    ToolOutput::error(text)
                } else {
                    ToolOutput::ok(text)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_reply_among_notifications() {
        let sse = "event: message\r\ndata: {\"method\":\"notifications/progress\"}\r\n\r\n\
                   data: {\"id\":7,\r\ndata: \"result\":{\"ok\":true}}\r\n\r\n\
                   data: {\"id\":8,\"result\":{}}\r\n\r\n";
        assert_eq!(find_reply("text/event-stream", sse, 7).unwrap()["result"]["ok"], true);
        assert!(find_reply("text/event-stream", sse, 9).is_none());
        assert!(find_reply("application/json", "{\"id\":1,\"result\":{}}", 1).is_some());
    }
}
