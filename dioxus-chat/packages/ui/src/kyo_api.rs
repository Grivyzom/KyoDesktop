//! Cliente HTTP tipado del backend de Kyō (`/api/v1`).
//!
//! Todo dato que muestra el escritorio sale de aquí: identidad (`auth/me`), perfil del
//! agente (`me/agent`), espacios con su árbol de páginas, bóvedas con carpetas/archivos y
//! notificaciones. Los modelos usan `#[serde(default)]` para tolerar campos nuevos u
//! omitidos por el backend sin romper la deserialización.
//!
//! Escritura de páginas (mismo protocolo que el editor de Kyō Web):
//! - `PATCH spaces/{id}/pages/{pid}/blocks` con solo los bloques cambiados → `{page, version}`.
//! - `PUT spaces/{id}/pages/{pid}` con campos parciales (`content`, `title`, ...) → página.
//! - Un `409` trae la página remota en `page`; se expone en [`ApiError::remote_page`].

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::settings::{load_auth_token, load_server_url};

const REQUEST_TIMEOUT_MS: u64 = 8000;
/// Las escrituras pueden llevar páginas grandes: más margen que las lecturas.
const WRITE_TIMEOUT_MS: u64 = 20000;

/// Error de una llamada al backend.
#[derive(Clone, Debug, PartialEq)]
pub struct ApiError {
    pub message: String,
    pub status: Option<u16>,
    /// Versión remota de la página cuando el backend responde `409 Conflict`.
    pub remote_page: Option<Box<SpacePage>>,
}

impl ApiError {
    fn new(message: impl Into<String>, status: Option<u16>) -> Self {
        Self { message: message.into(), status, remote_page: None }
    }

    /// `true` si el backend rechazó el token (401/403).
    pub fn is_auth(&self) -> bool {
        matches!(self.status, Some(401) | Some(403))
    }

    /// `true` si el backend detectó una edición concurrente (409).
    pub fn is_conflict(&self) -> bool {
        self.status == Some(409)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

// ── Modelos ─────────────────────────────────────────────────────────────────

/// Usuario autenticado (`GET auth/me`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct KyoUser {
    pub id: String,
    pub email: String,
    pub username: String,
    pub name: String,
    pub role: String,
}

impl KyoUser {
    pub fn display_name(&self) -> String {
        [&self.name, &self.username, &self.email]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_default()
    }
}

/// Perfil del agente de la cuenta (`GET me/agent`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct KyoAgent {
    pub name: String,
    pub preset: String,
    pub verbosity: String,
}

/// Último cambio registrado en un espacio.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct LastEdit {
    pub by_name: String,
    pub at: String,
    pub page_id: String,
    pub by_me: bool,
    pub unseen: bool,
}

/// Espacio de trabajo (`GET spaces`, `meta` de `GET spaces/{id}`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct SpaceSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub vault_id: Option<String>,
    pub updated_at: String,
    pub my_role: String,
    pub collaborators_count: u32,
    pub is_collab: bool,
    pub last_edit: Option<LastEdit>,
}

/// Página de un espacio. `parent_id` forma el árbol; `content` es markdown o un
/// arreglo JSON de bloques del editor web.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct SpacePage {
    pub id: String,
    pub parent_id: Option<String>,
    pub title: String,
    pub icon: String,
    pub content: String,
    pub version: u64,
    pub position: i64,
    pub is_group: bool,
    pub kind: String,
    pub updated_at: String,
    /// Permiso de edición por página, si el backend lo informa.
    pub can_edit: Option<bool>,
}

/// Espacio con todas sus páginas (`GET spaces/{id}`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct SpaceDetail {
    pub meta: SpaceSummary,
    pub pages: Vec<SpacePage>,
}

/// Bóveda (`GET vaults`, `vault` de `GET vaults/{id}`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct VaultSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub color: String,
    pub provider: String,
    pub status: String,
    pub file_count: u64,
    pub size_bytes: u64,
    pub updated_at: String,
}

/// Carpeta de una bóveda.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct VaultFolder {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
}

/// Archivo de una bóveda (`GET vaults/{id}/files`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct VaultFile {
    pub id: String,
    pub folder_id: Option<String>,
    pub name: String,
    pub ext: String,
    pub kind: String,
    pub size: u64,
    pub pinned: bool,
    pub updated_at: String,
}

/// Bóveda con carpetas y archivos.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VaultDetail {
    pub vault: VaultSummary,
    pub folders: Vec<VaultFolder>,
    pub files: Vec<VaultFile>,
}

#[derive(Deserialize)]
#[serde(default)]
struct Paged<T> {
    data: Vec<T>,
    total: Option<usize>,
    total_pages: Option<u32>,
}

impl<T> Default for Paged<T> {
    fn default() -> Self {
        Self { data: Vec::new(), total: None, total_pages: None }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct VaultEnvelope {
    vault: VaultSummary,
    folders: Vec<VaultFolder>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UnreadCount {
    unread_count: u64,
}

/// Cambios de bloques de una página (`PATCH spaces/{id}/pages/{pid}/blocks`). Solo viajan
/// los bloques modificados; el resto queda intacto en el servidor.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct BlockPatch {
    pub page_id: String,
    /// Bloques nuevos o cambiados, completos y con `updated_at` (ms).
    pub blocks: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deleted_block_ids: Vec<String>,
    /// Orden completo de la página tras el cambio.
    pub block_order: Vec<String>,
    pub order_updated_at: i64,
}

/// Respuesta de `PATCH .../blocks`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct BlockPatchResult {
    pub page: SpacePage,
    pub version: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ConflictBody {
    page: Option<SpacePage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WsTicket {
    ticket: String,
}

// ── Cliente ─────────────────────────────────────────────────────────────────

/// Cliente autenticado contra `{server}/api/v1`.
#[derive(Clone)]
pub struct KyoClient {
    api_base: String,
    token: String,
    http: reqwest::Client,
}

impl KyoClient {
    /// Construye el cliente validando URL (HTTPS salvo red local) y token.
    pub fn new(server_url: &str, token: &str) -> Result<Self, ApiError> {
        let clean_url = server_url.trim().trim_end_matches('/').to_string();
        if clean_url.is_empty() {
            return Err(ApiError::new("La URL del servidor no puede estar vacía.", None));
        }
        // Validación de protocolo seguro para evitar transmisión de token en texto plano
        if clean_url.starts_with("http://") {
            let is_local = clean_url.starts_with("http://localhost")
                || clean_url.starts_with("http://127.0.0.1")
                || clean_url.starts_with("http://[::1]");
            if !is_local {
                return Err(ApiError::new(
                    "Por seguridad, las conexiones remotas deben utilizar HTTPS para proteger su token.",
                    None,
                ));
            }
        } else if !clean_url.starts_with("https://") {
            return Err(ApiError::new(
                "Protocolo no válido. La URL debe comenzar con https:// (o http:// para red local).",
                None,
            ));
        }

        let token = token.trim().to_string();
        if token.is_empty() {
            return Err(ApiError::new(
                "No se ha ingresado ningún Token Key. Ingrese su token para conectar.",
                Some(401),
            ));
        }

        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(REQUEST_TIMEOUT_MS))
            .build()
            .map_err(|e| ApiError::new(format!("Error inicializando cliente HTTP: {e}"), None))?;

        let api_base = if clean_url.ends_with("/api/v1") {
            clean_url
        } else {
            format!("{clean_url}/api/v1")
        };

        Ok(Self { api_base, token, http })
    }

    /// Cliente con la URL y el token guardados en `session.json`.
    pub fn from_session() -> Result<Self, ApiError> {
        Self::new(&load_server_url(), &load_auth_token())
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.api_base, path.trim_start_matches('/'))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let req = self.http.get(self.url(path));
        self.send(req, path, false).await
    }

    /// Envía un cuerpo JSON con `method` (PUT/PATCH/POST).
    async fn send_json<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let req = self
            .http
            .request(method, self.url(path))
            .timeout(std::time::Duration::from_millis(WRITE_TIMEOUT_MS))
            .json(body);
        self.send(req, path, true).await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
        path: &str,
        write: bool,
    ) -> Result<T, ApiError> {
        let res = req
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| ApiError::new(format!("No se pudo conectar con el servidor: {e}"), None))?;

        let status = res.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            let message = if write {
                "Kyō rechazó la escritura con este Token Key. Genera uno nuevo en kyo.broco.dev con permiso de edición y guárdalo en el Panel de control."
            } else {
                "Token de autenticación rechazado. Verifique que el Token Key sea válido y no haya expirado."
            };
            return Err(ApiError::new(message, Some(status.as_u16())));
        }
        if status == reqwest::StatusCode::CONFLICT {
            let body: ConflictBody = res.json().await.unwrap_or_default();
            return Err(ApiError {
                message: "Otra persona cambió esta página mientras editabas.".to_string(),
                status: Some(409),
                remote_page: body.page.map(Box::new),
            });
        }
        if !status.is_success() {
            return Err(ApiError::new(
                format!("El servidor respondió con código HTTP {} en /{}.", status.as_u16(), path),
                Some(status.as_u16()),
            ));
        }
        res.json::<T>()
            .await
            .map_err(|e| ApiError::new(format!("Respuesta inválida de /{path}: {e}"), Some(status.as_u16())))
    }

    /// Recorre todas las páginas de un listado paginado. Devuelve `(items, total)`.
    async fn get_all<T: DeserializeOwned>(&self, path: &str) -> Result<(Vec<T>, usize), ApiError> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let first: Paged<T> = self.get(&format!("{path}{sep}page=1&page_size=100")).await?;
        let total_pages = first.total_pages.unwrap_or(1).max(1);
        let mut total = first.total;
        let mut items = first.data;
        for page in 2..=total_pages.min(50) {
            let next: Paged<T> = self.get(&format!("{path}{sep}page={page}&page_size=100")).await?;
            total = total.or(next.total);
            items.extend(next.data);
        }
        let total = total.unwrap_or(items.len());
        Ok((items, total))
    }

    pub async fn me(&self) -> Result<KyoUser, ApiError> {
        self.get("auth/me").await
    }

    pub async fn agent(&self) -> Result<KyoAgent, ApiError> {
        self.get("me/agent").await
    }

    pub async fn spaces(&self) -> Result<(Vec<SpaceSummary>, usize), ApiError> {
        self.get_all("spaces").await
    }

    pub async fn space(&self, id: &str) -> Result<SpaceDetail, ApiError> {
        self.get(&format!("spaces/{id}")).await
    }

    /// Página completa, con `content` y `version` actuales.
    pub async fn page(&self, space_id: &str, page_id: &str) -> Result<SpacePage, ApiError> {
        self.get(&format!("spaces/{space_id}/pages/{page_id}")).await
    }

    /// Reemplaza el `content` de una página (páginas markdown). `base_version` activa la
    /// concurrencia optimista del backend: si la página ya no está en esa versión responde
    /// `409 version_conflict` con la página remota.
    pub async fn update_page_content(
        &self,
        space_id: &str,
        page_id: &str,
        content: &str,
        base_version: u64,
    ) -> Result<SpacePage, ApiError> {
        let body = serde_json::json!({ "content": content, "version": base_version });
        self.send_json(reqwest::Method::PUT, &format!("spaces/{space_id}/pages/{page_id}"), &body).await
    }

    /// Aplica cambios de bloques (páginas de bloques del editor web).
    pub async fn patch_page_blocks(&self, space_id: &str, patch: &BlockPatch) -> Result<BlockPatchResult, ApiError> {
        let path = format!("spaces/{space_id}/pages/{}/blocks", patch.page_id);
        self.send_json(reqwest::Method::PATCH, &path, patch).await
    }

    /// Ticket de un solo uso para abrir el WebSocket de un espacio.
    pub async fn ws_ticket(&self) -> Result<String, ApiError> {
        let t: WsTicket = self.send_json(reqwest::Method::POST, "auth/ws-ticket", &serde_json::json!({})).await?;
        if t.ticket.is_empty() {
            return Err(ApiError::new("El servidor no entregó ticket de WebSocket.", None));
        }
        Ok(t.ticket)
    }

    /// Origen web del servidor (`https://host`), para la cabecera `Origin` del WebSocket.
    pub fn web_origin(&self) -> String {
        self.api_base.trim_end_matches("/api/v1").to_string()
    }

    /// URL `ws(s)://.../api/v1/spaces/{id}/ws?ticket=...` del canal en vivo de un espacio.
    pub fn space_ws_url(&self, space_id: &str, ticket: &str) -> String {
        let base = if let Some(rest) = self.api_base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.api_base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            self.api_base.clone()
        };
        format!("{base}/spaces/{space_id}/ws?ticket={}", percent_encode(ticket))
    }

    pub async fn vaults(&self) -> Result<(Vec<VaultSummary>, usize), ApiError> {
        self.get_all("vaults").await
    }

    pub async fn vault(&self, id: &str) -> Result<VaultDetail, ApiError> {
        let env: VaultEnvelope = self.get(&format!("vaults/{id}")).await?;
        let (files, _) = self.get_all::<VaultFile>(&format!("vaults/{id}/files")).await?;
        Ok(VaultDetail { vault: env.vault, folders: env.folders, files })
    }

    pub async fn unread_notifications(&self) -> Result<u64, ApiError> {
        let c: UnreadCount = self.get("notifications/unread-count").await?;
        Ok(c.unread_count)
    }
}

/// Formatea bytes como `12.3 MB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Recorta un timestamp ISO-8601 a `YYYY-MM-DD HH:MM`.
pub fn short_datetime(iso: &str) -> String {
    let s = iso.replace('T', " ");
    s.chars().take(16).collect()
}

/// Codifica un valor para query string (RFC 3986, conjunto no reservado).
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_uses_secure_scheme_and_encodes_ticket() {
        let c = KyoClient::new("https://kyo.example.dev/", "tok").unwrap();
        assert_eq!(
            c.space_ws_url("ab12", "a+b/c="),
            "wss://kyo.example.dev/api/v1/spaces/ab12/ws?ticket=a%2Bb%2Fc%3D"
        );
        assert_eq!(c.web_origin(), "https://kyo.example.dev");
        let local = KyoClient::new("http://localhost:8090", "tok").unwrap();
        assert!(local.space_ws_url("x", "t").starts_with("ws://localhost:8090/api/v1/"));
    }

    #[test]
    fn block_patch_omits_empty_deletions() {
        let patch = BlockPatch { page_id: "p".into(), block_order: vec!["a".into()], ..Default::default() };
        let json = serde_json::to_value(&patch).unwrap();
        assert!(json.get("deleted_block_ids").is_none());
        assert_eq!(json["block_order"], serde_json::json!(["a"]));
    }
}
