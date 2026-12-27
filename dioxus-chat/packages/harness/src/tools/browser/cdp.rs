//! Conexión con un navegador Chromium por el protocolo DevTools.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Chrome pregunta al usuario si acepta la conexión con su perfil habitual.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);

type Reply = Result<Value, String>;

#[derive(Default)]
struct Shared {
    /// `None`: la conexión se cerró.
    waiting: Mutex<Option<HashMap<u64, oneshot::Sender<Reply>>>>,
    /// Aviso (`alert`, `confirm`…) abierto en cada pestaña; la página no responde hasta que se atiende.
    dialogs: Mutex<HashMap<String, String>>,
}

pub struct Cdp {
    outbox: mpsc::UnboundedSender<Message>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    /// Es el navegador habitual del usuario, no el perfil propio de Kyo.
    pub own_profile: bool,
}

impl Cdp {
    async fn connect(url: &str, timeout: Duration, own_profile: bool) -> Result<Self, String> {
        // Las respuestas pueden ser mayores que el límite habitual.
        let config = WebSocketConfig::default().max_message_size(Some(64 << 20)).max_frame_size(Some(64 << 20));
        let connecting = tokio_tungstenite::connect_async_with_config(url, Some(config), true);
        let (socket, _) = tokio::time::timeout(timeout, connecting)
            .await
            .map_err(|_| "El navegador no aceptó la conexión a tiempo".to_string())?
            .map_err(|e| format!("El navegador rechazó la conexión: {e}"))?;
        let (mut write, mut read) = socket.split();
        let (outbox, mut queue) = mpsc::unbounded_channel::<Message>();
        let shared = Arc::new(Shared { waiting: Mutex::new(Some(HashMap::new())), dialogs: Mutex::default() });
        let state = shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    message = queue.recv() => match message {
                        Some(m) => if write.send(m).await.is_err() { break },
                        None => break,
                    },
                    message = read.next() => match message {
                        Some(Ok(Message::Text(text))) => state.receive(&text),
                        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    },
                }
            }
            // Al soltar los avisos, quien espera recibe un error.
            state.waiting.lock().unwrap().take();
        });
        Ok(Self { outbox, shared, next_id: AtomicU64::new(1), own_profile })
    }

    pub fn is_open(&self) -> bool {
        self.shared.waiting.lock().unwrap().is_some()
    }

    /// `session` vacía: el propio navegador.
    pub async fn call(&self, session: &str, method: &str, params: Value) -> Reply {
        const CLOSED: &str = "Se cerró el navegador; vuelve a abrir la página con browser_open";
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if !session.is_empty() {
            message["sessionId"] = session.into();
        }
        let (tx, rx) = oneshot::channel();
        self.shared.waiting.lock().unwrap().as_mut().ok_or(CLOSED)?.insert(id, tx);
        self.outbox.send(Message::text(message.to_string())).map_err(|_| CLOSED)?;
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(reply) => reply.map_err(|_| CLOSED.to_string())?,
            Err(_) => {
                if let Some(waiting) = self.shared.waiting.lock().unwrap().as_mut() {
                    waiting.remove(&id);
                }
                Err(match self.shared.dialogs.lock().unwrap().get(session) {
                    Some(text) => format!(
                        "La página muestra un aviso que debe responder el usuario en el navegador: «{text}». \
                         Pídeselo y después usa browser_read."
                    ),
                    None => "La página no respondió a tiempo".into(),
                })
            }
        }
    }
}

impl Shared {
    fn receive(&self, text: &str) {
        let Ok(mut message) = serde_json::from_str::<Value>(text) else { return };
        if let Some(id) = message["id"].as_u64() {
            let reply = match message["error"]["message"].as_str() {
                Some(e) => Err(e.to_string()),
                None => Ok(message["result"].take()),
            };
            let waiting = self.waiting.lock().unwrap().as_mut().and_then(|w| w.remove(&id));
            if let Some(tx) = waiting {
                let _ = tx.send(reply);
            }
            return;
        }
        let session = message["sessionId"].as_str().unwrap_or_default().to_string();
        match message["method"].as_str() {
            Some("Page.javascriptDialogOpening") => {
                let text = message["params"]["message"].as_str().unwrap_or_default();
                self.dialogs.lock().unwrap().insert(session, text.chars().take(300).collect());
            }
            Some("Page.javascriptDialogClosed") => {
                self.dialogs.lock().unwrap().remove(&session);
            }
            _ => {}
        }
    }
}

/// Se comparte entre conversaciones: con el perfil del usuario, Chrome pide permiso en cada conexión.
static CURRENT: tokio::sync::Mutex<Option<Arc<Cdp>>> = tokio::sync::Mutex::const_new(None);

/// Usa el navegador habitual si el usuario activó en él el control remoto
/// (`chrome://inspect/#remote-debugging`); si no, abre una ventana con un perfil propio de Kyo, que
/// conserva sus sesiones de una vez para otra.
pub async fn browser() -> Result<Arc<Cdp>, String> {
    let mut current = CURRENT.lock().await;
    if let Some(cdp) = current.as_ref().filter(|c| c.is_open()) {
        return Ok(cdp.clone());
    }
    let cdp = Arc::new(connect_any().await?);
    *current = Some(cdp.clone());
    Ok(cdp)
}

async fn connect_any() -> Result<Cdp, String> {
    for data in user_data_dirs() {
        if let Some(url) = running_at(&data).await {
            return Cdp::connect(&url, CONSENT_TIMEOUT, true).await;
        }
    }
    let profile = kyo_profile()?;
    if let Some(url) = running_at(&profile).await {
        return Cdp::connect(&url, CALL_TIMEOUT, false).await;
    }
    launch(&profile).await
}

/// Dirección del navegador que usa esa carpeta de datos, si está abierto y admite control.
async fn running_at(data: &Path) -> Option<String> {
    let text = std::fs::read_to_string(data.join("DevToolsActivePort")).ok()?;
    let (port, path) = text.trim().split_once('\n')?;
    let (port, path) = (port.trim().parse::<u16>().ok()?, path.trim());
    // El archivo queda atrás al cerrar el navegador.
    let probe = TcpStream::connect(("127.0.0.1", port));
    tokio::time::timeout(Duration::from_secs(2), probe).await.ok()?.ok()?;
    path.starts_with("/devtools/browser").then(|| format!("ws://127.0.0.1:{port}{path}"))
}

async fn launch(profile: &Path) -> Result<Cdp, String> {
    let program = find_program().ok_or("No se encontró Chrome, Edge ni Brave en este equipo")?;
    std::fs::create_dir_all(profile).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(profile.join("DevToolsActivePort"));
    std::process::Command::new(program)
        .arg(format!("--user-data-dir={}", profile.display()))
        // Puerto libre al azar, solo accesible desde este equipo.
        .args(["--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check", "about:blank"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("No se pudo abrir el navegador: {e}"))?;
    for _ in 0..80 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Some(url) = running_at(profile).await {
            return Cdp::connect(&url, CALL_TIMEOUT, false).await;
        }
    }
    Err("El navegador se abrió, pero no admite control. Ciérralo y vuelve a intentarlo.".into())
}

#[cfg(windows)]
fn kyo_profile() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("No se encontró la carpeta de datos del usuario")?;
    Ok(PathBuf::from(base).join("kyo").join("navegador"))
}

#[cfg(not(windows))]
fn kyo_profile() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("No se encontró la carpeta personal")?;
    Ok(PathBuf::from(home).join(".config").join("kyo").join("navegador"))
}

#[cfg(windows)]
fn user_data_dirs() -> Vec<PathBuf> {
    let Some(base) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return Vec::new() };
    [r"Google\Chrome", r"Microsoft\Edge", r"BraveSoftware\Brave-Browser"]
        .iter()
        .map(|p| base.join(p).join("User Data"))
        .collect()
}

#[cfg(target_os = "macos")]
fn user_data_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    vec![home.join("Library/Application Support/Google/Chrome")]
}

#[cfg(not(any(windows, target_os = "macos")))]
fn user_data_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    ["google-chrome", "chromium"].iter().map(|p| home.join(".config").join(p)).collect()
}

fn find_program() -> Option<PathBuf> {
    #[cfg(windows)]
    let found = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .flat_map(|base| {
            [
                r"Google\Chrome\Application\chrome.exe",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
                r"Microsoft\Edge\Application\msedge.exe",
            ]
            .map(|p| PathBuf::from(&base).join(p))
        })
        .find(|p| p.is_file());
    #[cfg(not(windows))]
    let found = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/microsoft-edge",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file());
    found
}
