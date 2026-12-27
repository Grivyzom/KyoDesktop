//! Backend de la terminal integrada de Kyo Desktop.
//!
//! - Sesiones locales (CMD, PowerShell, pwsh, WSL, SSH) sobre ConPTY mediante `portable-pty`.
//! - Sesiones de administrador: un proceso no elevado no puede crear un ConPTY y lanzar en él un
//!   proceso elevado (CreateProcess no eleva, y ShellExecute "runas" no acepta el atributo
//!   PSEUDOCONSOLE). Por eso relanzamos este mismo ejecutable con `ShellExecuteExW("runas")` en modo
//!   helper (`--kyo-term-helper`). El helper, ya elevado tras el aviso de UAC, crea su propio ConPTY
//!   con el shell y hace de puente a través de dos named pipes creadas por la app:
//!     `<base>-out` (helper → app, bytes de salida en crudo) y
//!     `<base>-in`  (app → helper, tramas `[tipo u8][len u32 LE][payload]`).
//!   Ambos extremos se autentican por PID (`GetNamedPipeClientProcessId` / `GetNamedPipeServerProcessId`)
//!   para que ningún otro proceso del usuario pueda colarse en una sesión elevada.
//! - Descubrimiento de shells instalados, distros de WSL (`wsl -l -q`) y hosts de `~/.ssh/config`.
//!   Nunca se guardan contraseñas: SSH pide la contraseña dentro de la propia terminal.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// Argumento que activa el modo helper elevado del ejecutable.
pub const HELPER_FLAG: &str = "--kyo-term-helper";

const FRAME_INPUT: u8 = 0;
const FRAME_RESIZE: u8 = 1;

// ---------------------------------------------------------------------------
// Tipos públicos
// ---------------------------------------------------------------------------

/// Shell local detectado en el sistema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShellInfo {
    pub id: String,
    pub label: String,
    pub path: String,
}

/// Host SSH (de `~/.ssh/config` o usado recientemente). Nunca incluye credenciales.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SshHost {
    /// Alias de `~/.ssh/config` (si existe, se conecta con `ssh <alias>`).
    #[serde(default)]
    pub alias: Option<String>,
    pub host: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
}

impl SshHost {
    pub fn display(&self) -> String {
        if let Some(a) = &self.alias {
            return a.clone();
        }
        let mut s = String::new();
        if let Some(u) = &self.user {
            s.push_str(u);
            s.push('@');
        }
        s.push_str(&self.host);
        if let Some(p) = self.port {
            if p != 22 {
                s.push_str(&format!(":{p}"));
            }
        }
        s
    }
}

/// Todo lo que la vista necesita para ofrecer tipos de terminal.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TerminalCatalog {
    pub shells: Vec<ShellInfo>,
    pub wsl_distros: Vec<String>,
    pub wsl_error: Option<String>,
    pub ssh_path: Option<String>,
    pub ssh_config_hosts: Vec<SshHost>,
    pub ssh_recent: Vec<SshHost>,
}

/// Qué abrir en una pestaña.
#[derive(Clone, Debug, PartialEq)]
pub enum TermSpec {
    Shell { id: String, elevated: bool },
    Wsl { distro: String },
    Ssh(SshHost),
}

impl TermSpec {
    pub fn title(&self, catalog: &TerminalCatalog) -> String {
        match self {
            TermSpec::Shell { id, elevated } => {
                let base = catalog
                    .shells
                    .iter()
                    .find(|s| &s.id == id)
                    .map(|s| s.label.clone())
                    .unwrap_or_else(|| id.clone());
                if *elevated {
                    format!("{base} (Admin)")
                } else {
                    base
                }
            }
            TermSpec::Wsl { distro } => distro.clone(),
            TermSpec::Ssh(h) => format!("ssh {}", h.display()),
        }
    }
}

/// Eventos que produce una sesión.
#[derive(Debug)]
pub enum TermEvent {
    Output(Vec<u8>),
    Exit(Option<u32>),
}

// ---------------------------------------------------------------------------
// Descubrimiento
// ---------------------------------------------------------------------------

fn system_root() -> PathBuf {
    PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()))
}

fn search_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

/// Resuelve un shell por id a (programa, argumentos). Solo admite shells conocidos: el helper
/// elevado usa esta misma función, así no puede elevar comandos arbitrarios.
pub fn resolve_shell(id: &str) -> Option<(PathBuf, Vec<String>)> {
    match id {
        "cmd" => {
            let p = std::env::var("ComSpec")
                .map(PathBuf::from)
                .ok()
                .filter(|p| p.is_file())
                .unwrap_or_else(|| system_root().join("System32").join("cmd.exe"));
            p.is_file().then(|| (p, vec![]))
        }
        "powershell" => {
            let p = system_root()
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe");
            let p = if p.is_file() { Some(p) } else { search_path("powershell.exe") };
            p.map(|p| (p, vec!["-NoLogo".to_string()]))
        }
        "pwsh" => {
            let p = search_path("pwsh.exe").or_else(|| {
                let pf = std::env::var("ProgramFiles").ok()?;
                let p = Path::new(&pf).join("PowerShell").join("7").join("pwsh.exe");
                p.is_file().then_some(p)
            });
            p.map(|p| (p, vec!["-NoLogo".to_string()]))
        }
        _ => None,
    }
}

fn detect_shells() -> Vec<ShellInfo> {
    [("cmd", "Símbolo del sistema"), ("powershell", "Windows PowerShell"), ("pwsh", "PowerShell 7")]
        .into_iter()
        .filter_map(|(id, label)| {
            resolve_shell(id).map(|(p, _)| ShellInfo {
                id: id.to_string(),
                label: label.to_string(),
                path: p.to_string_lossy().into_owned(),
            })
        })
        .collect()
}

fn wsl_exe() -> Option<PathBuf> {
    let p = system_root().join("System32").join("wsl.exe");
    if p.is_file() {
        Some(p)
    } else {
        search_path("wsl.exe")
    }
}

/// `wsl.exe` escribe en UTF-16LE salvo que `WSL_UTF8=1`; detecta ambos.
fn decode_wsl_output(bytes: &[u8]) -> String {
    let zeros = bytes.iter().filter(|b| **b == 0).count();
    if bytes.len() >= 2 && zeros * 4 >= bytes.len() {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
    .replace(['\u{feff}', '\0'], "")
}

fn list_wsl_distros() -> (Vec<String>, Option<String>) {
    let Some(exe) = wsl_exe() else {
        return (vec![], Some("WSL no está instalado".into()));
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["-l", "-q"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    match cmd.output() {
        Ok(out) if out.status.success() => {
            let text = decode_wsl_output(&out.stdout);
            let distros = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                // Distros internas de Docker Desktop: no son shells utilizables.
                .filter(|l| !l.starts_with("docker-desktop"))
                .map(str::to_string)
                .collect::<Vec<_>>();
            let err = distros.is_empty().then(|| "No hay distribuciones de WSL instaladas".to_string());
            (distros, err)
        }
        Ok(out) => {
            let msg = decode_wsl_output(&out.stdout);
            let first = msg.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("WSL no disponible");
            (vec![], Some(first.to_string()))
        }
        Err(e) => (vec![], Some(format!("No se pudo ejecutar wsl.exe: {e}"))),
    }
}

fn ssh_exe() -> Option<PathBuf> {
    search_path("ssh.exe").or_else(|| {
        let p = system_root().join("System32").join("OpenSSH").join("ssh.exe");
        p.is_file().then_some(p)
    })
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(PathBuf::from)
}

/// Lee los `Host` concretos (sin comodines) de `~/.ssh/config`.
pub fn parse_ssh_config(text: &str) -> Vec<SshHost> {
    let mut hosts: Vec<SshHost> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim().trim_start_matches('=').trim()),
            None => continue,
        };
        let value = value.trim_matches('"');
        match key.as_str() {
            "host" => {
                current.clear();
                for name in value.split_whitespace() {
                    if name.contains(['*', '?', '!']) {
                        continue;
                    }
                    hosts.push(SshHost {
                        alias: Some(name.to_string()),
                        host: name.to_string(),
                        user: None,
                        port: None,
                    });
                    current.push(hosts.len() - 1);
                }
            }
            "match" => current.clear(),
            "hostname" => current.iter().for_each(|&i| hosts[i].host = value.to_string()),
            "user" => current.iter().for_each(|&i| hosts[i].user = Some(value.to_string())),
            "port" => {
                if let Ok(p) = value.parse() {
                    current.iter().for_each(|&i| hosts[i].port = Some(p));
                }
            }
            _ => {}
        }
    }
    hosts
}

fn read_ssh_config_hosts() -> Vec<SshHost> {
    home_dir()
        .map(|h| h.join(".ssh").join("config"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse_ssh_config(&t))
        .unwrap_or_default()
}

fn prefs_path() -> Option<PathBuf> {
    std::env::var("APPDATA")
        .ok()
        .map(|a| PathBuf::from(a).join("kyo").join("terminal.json"))
}

#[derive(Default, Serialize, Deserialize)]
struct TerminalPrefs {
    #[serde(default)]
    ssh_recent: Vec<SshHost>,
}

fn load_prefs() -> TerminalPrefs {
    prefs_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Recuerda un host SSH usado (solo host/usuario/puerto, jamás contraseñas).
pub fn remember_ssh_host(host: &SshHost) {
    if host.alias.is_some() {
        return; // ya está en ~/.ssh/config
    }
    let mut prefs = load_prefs();
    prefs.ssh_recent.retain(|h| h != host);
    prefs.ssh_recent.insert(0, host.clone());
    prefs.ssh_recent.truncate(8);
    if let Some(p) = prefs_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&prefs) {
            let _ = std::fs::write(p, json);
        }
    }
}

pub fn forget_ssh_host(host: &SshHost) {
    let mut prefs = load_prefs();
    prefs.ssh_recent.retain(|h| h != host);
    if let (Some(p), Ok(json)) = (prefs_path(), serde_json::to_string_pretty(&prefs)) {
        let _ = std::fs::write(p, json);
    }
}

/// Detecta shells, distros de WSL y hosts SSH. Bloqueante (lanza `wsl.exe`): llamar fuera del hilo de UI.
pub fn discover_catalog() -> TerminalCatalog {
    let (wsl_distros, wsl_error) = list_wsl_distros();
    TerminalCatalog {
        shells: detect_shells(),
        wsl_distros,
        wsl_error,
        ssh_path: ssh_exe().map(|p| p.to_string_lossy().into_owned()),
        ssh_config_hosts: read_ssh_config_hosts(),
        ssh_recent: load_prefs().ssh_recent,
    }
}

// ---------------------------------------------------------------------------
// Validación de argumentos (evita inyección de opciones en ssh/wsl)
// ---------------------------------------------------------------------------

fn is_safe_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.len() <= 255
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-:[]%".contains(c))
}

fn is_safe_distro(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| !c.is_control() && c != '"')
}

/// Valida un host SSH introducido a mano.
pub fn validate_ssh_host(h: &SshHost) -> Result<(), String> {
    if let Some(a) = &h.alias {
        if !is_safe_token(a) {
            return Err("Alias SSH no válido".into());
        }
        return Ok(());
    }
    if !is_safe_token(&h.host) {
        return Err("Host no válido".into());
    }
    if let Some(u) = &h.user {
        if !is_safe_token(u) || u.contains(['[', ']', ':']) {
            return Err("Usuario no válido".into());
        }
    }
    if h.port == Some(0) {
        return Err("Puerto no válido".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sesiones
// ---------------------------------------------------------------------------

type SharedMaster = Arc<Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>>;

enum Backend {
    Local {
        master: SharedMaster,
        killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    },
    #[cfg(windows)]
    Elevated,
}

struct Session {
    writer: Box<dyn Write + Send>,
    backend: Backend,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static SESSIONS: LazyLock<Mutex<HashMap<u64, Session>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn pty_size(cols: u16, rows: u16) -> portable_pty::PtySize {
    portable_pty::PtySize {
        rows: rows.max(2),
        cols: cols.max(10),
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn build_command(spec: &TermSpec) -> Result<portable_pty::CommandBuilder, String> {
    let mut cmd = match spec {
        TermSpec::Shell { id, .. } => {
            let (prog, args) = resolve_shell(id).ok_or_else(|| format!("Shell no disponible: {id}"))?;
            let mut c = portable_pty::CommandBuilder::new(prog);
            c.args(args);
            c
        }
        TermSpec::Wsl { distro } => {
            if !is_safe_distro(distro) {
                return Err("Nombre de distribución no válido".into());
            }
            let exe = wsl_exe().ok_or("WSL no está instalado")?;
            let mut c = portable_pty::CommandBuilder::new(exe);
            c.args(["-d", distro.as_str(), "--cd", "~"]);
            c
        }
        TermSpec::Ssh(h) => {
            validate_ssh_host(h)?;
            let exe = ssh_exe().ok_or("No se encontró ssh.exe (instala el cliente OpenSSH de Windows)")?;
            let mut c = portable_pty::CommandBuilder::new(exe);
            if let Some(alias) = &h.alias {
                c.arg(alias);
            } else {
                if let Some(p) = h.port {
                    c.args(["-p", &p.to_string()]);
                }
                let target = match &h.user {
                    Some(u) => format!("{u}@{}", h.host),
                    None => h.host.clone(),
                };
                c.arg("--");
                c.arg(target);
            }
            c.env("TERM", "xterm-256color");
            c
        }
    };
    if let Some(home) = home_dir() {
        cmd.cwd(home);
    }
    Ok(cmd)
}

/// Abre una sesión local sobre ConPTY. Devuelve el id y el canal de eventos.
fn spawn_local(spec: &TermSpec, cols: u16, rows: u16) -> Result<(u64, UnboundedReceiver<TermEvent>), String> {
    let cmd = build_command(spec)?;
    let pair = portable_pty::native_pty_system()
        .openpty(pty_size(cols, rows))
        .map_err(|e| format!("No se pudo crear el pseudoterminal: {e}"))?;
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("No se pudo iniciar el proceso: {e}"))?;
    drop(pair.slave);
    let reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let killer = child.clone_killer();
    let master: SharedMaster = Arc::new(Mutex::new(Some(pair.master)));

    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = unbounded_channel();
    let exit_code: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));

    // Waiter: al terminar el proceso cierra el ConPTY (si no, el lector nunca recibe EOF).
    {
        let master = master.clone();
        let exit_code = exit_code.clone();
        std::thread::spawn(move || {
            let code = child.wait().ok().map(|s| s.exit_code());
            *exit_code.lock().unwrap() = code;
            let m = master.lock().unwrap().take();
            drop(m);
        });
    }
    spawn_reader(reader, tx, move || *exit_code.lock().unwrap());

    SESSIONS.lock().unwrap().insert(
        id,
        Session {
            writer,
            backend: Backend::Local { master, killer },
        },
    );
    Ok((id, rx))
}

fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    tx: UnboundedSender<TermEvent>,
    exit_code: impl FnOnce() -> Option<u32> + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(TermEvent::Output(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = tx.send(TermEvent::Exit(exit_code()));
    });
}

/// Abre una sesión. Las elevadas muestran el aviso de UAC; llamar fuera del hilo de UI.
pub fn open_session(spec: &TermSpec, cols: u16, rows: u16) -> Result<(u64, UnboundedReceiver<TermEvent>), String> {
    match spec {
        TermSpec::Shell { id, elevated: true } => {
            #[cfg(windows)]
            {
                elevated::spawn_elevated(id, cols, rows)
            }
            #[cfg(not(windows))]
            {
                let _ = id;
                Err("Solo disponible en Windows".into())
            }
        }
        _ => spawn_local(spec, cols, rows),
    }
}

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + payload.len());
    f.push(kind);
    f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    f.extend_from_slice(payload);
    f
}

/// Envía teclas/pegado a la sesión.
pub fn write_input(id: u64, data: &[u8]) {
    let mut map = SESSIONS.lock().unwrap();
    if let Some(s) = map.get_mut(&id) {
        let res = match s.backend {
            Backend::Local { .. } => s.writer.write_all(data),
            #[cfg(windows)]
            Backend::Elevated => s.writer.write_all(&frame(FRAME_INPUT, data)),
        };
        let _ = res.and_then(|_| s.writer.flush());
    }
}

/// Copia texto al portapapeles del sistema.
pub fn write_clipboard(text: String) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(text))
        .map_err(|e| format!("No se pudo copiar al portapapeles: {e}"))
}

/// Texto del portapapeles; vacío si contiene otra cosa (una imagen, por ejemplo).
pub fn read_clipboard() -> Result<String, String> {
    match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
        Ok(text) => Ok(text),
        Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
        Err(e) => Err(format!("No se pudo leer el portapapeles: {e}")),
    }
}

/// Redimensiona el pseudoterminal.
pub fn resize(id: u64, cols: u16, rows: u16) {
    let mut map = SESSIONS.lock().unwrap();
    if let Some(s) = map.get_mut(&id) {
        match &s.backend {
            Backend::Local { master, .. } => {
                if let Some(m) = master.lock().unwrap().as_ref() {
                    let _ = m.resize(pty_size(cols, rows));
                }
            }
            #[cfg(windows)]
            Backend::Elevated => {
                let mut p = Vec::with_capacity(4);
                p.extend_from_slice(&cols.to_le_bytes());
                p.extend_from_slice(&rows.to_le_bytes());
                let _ = s.writer.write_all(&frame(FRAME_RESIZE, &p));
                let _ = s.writer.flush();
            }
        }
    }
}

/// Cierra la sesión: mata el proceso local o, en las elevadas, cierra la pipe de entrada para que
/// el helper termine su shell y salga.
pub fn close_session(id: u64) {
    let session = SESSIONS.lock().unwrap().remove(&id);
    if let Some(mut s) = session {
        if let Backend::Local { killer, .. } = &mut s.backend {
            let _ = killer.kill();
        }
        drop(s);
    }
}

/// Cierra todas las sesiones (al salir de la app).
pub fn close_all_sessions() {
    let ids: Vec<u64> = SESSIONS.lock().unwrap().keys().copied().collect();
    for id in ids {
        close_session(id);
    }
}

/// Alternativa sin puente: abre el shell elevado en su propia ventana de consola externa.
pub fn open_external_elevated(shell_id: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        elevated::open_external(shell_id)
    }
    #[cfg(not(windows))]
    {
        let _ = shell_id;
        Err("Solo disponible en Windows".into())
    }
}

// ---------------------------------------------------------------------------
// Helper elevado (lado del proceso con permisos de administrador)
// ---------------------------------------------------------------------------

/// Si el proceso se lanzó como helper elevado, ejecuta el puente y devuelve su código de salida.
/// Debe llamarse al inicio de `main`, antes de crear ninguna ventana.
pub fn run_helper_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(HELPER_FLAG) {
        return None;
    }
    #[cfg(windows)]
    {
        Some(elevated::run_helper(&args[2..]))
    }
    #[cfg(not(windows))]
    {
        Some(2)
    }
}

#[cfg(windows)]
mod elevated {
    use super::*;
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{GetExitCodeProcess, GetProcessId, WaitForSingleObject};
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

    const CONNECT_TIMEOUT_MS: u32 = 30_000;

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Entrecomilla un argumento según las reglas de `CommandLineToArgvW`.
    fn quote_arg(a: &str) -> String {
        if !a.is_empty() && !a.contains([' ', '\t', '"']) {
            return a.to_string();
        }
        let mut out = String::from("\"");
        let mut backslashes = 0;
        for c in a.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.push_str(&"\\".repeat(backslashes));
                    out.push(c);
                    backslashes = 0;
                }
            }
        }
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
        out
    }

    fn random_hex() -> String {
        let mut b = [0u8; 16];
        let _ = getrandom::getrandom(&mut b);
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// `HANDLE` no es `Send`; lo transportamos como entero.
    #[derive(Clone, Copy)]
    struct RawH(isize);
    impl RawH {
        fn h(self) -> HANDLE {
            HANDLE(self.0 as *mut _)
        }
    }

    struct OwnedProcess(RawH);
    impl Drop for OwnedProcess {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0.h());
            }
        }
    }

    fn create_pipe(name: &str, inbound: bool) -> Result<File, String> {
        let wname = wide(std::ffi::OsStr::new(name));
        let access = if inbound { PIPE_ACCESS_INBOUND } else { PIPE_ACCESS_OUTBOUND };
        let h = unsafe {
            CreateNamedPipeW(
                PCWSTR(wname.as_ptr()),
                access | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 * 1024,
                64 * 1024,
                0,
                None,
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_invalid() {
            return Err(format!("No se pudo crear la pipe del puente: {:?}", unsafe { GetLastError() }));
        }
        Ok(unsafe { File::from_raw_handle(h.0 as _) })
    }

    fn connect_and_verify(pipe: &File, expected_pid: u32) -> Result<(), String> {
        let h = HANDLE(pipe.as_raw_handle() as _);
        if let Err(e) = unsafe { ConnectNamedPipe(h, None) } {
            if e.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                return Err(format!("El helper elevado no se conectó: {e}"));
            }
        }
        let mut pid = 0u32;
        unsafe { GetNamedPipeClientProcessId(h, &mut pid) }.map_err(|e| e.to_string())?;
        if pid != expected_pid {
            return Err("Conexión rechazada: el cliente de la pipe no es el helper elevado".into());
        }
        Ok(())
    }

    fn shell_execute_runas(file: &std::ffi::OsStr, params: &str, show: i32, keep_process: bool) -> Result<Option<HANDLE>, String> {
        let verb = wide(std::ffi::OsStr::new("runas"));
        let wfile = wide(file);
        let wparams = wide(std::ffi::OsStr::new(params));
        let wdir = home_dir().map(|h| wide(h.as_os_str()));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: if keep_process { SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC } else { SEE_MASK_NOASYNC },
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(wfile.as_ptr()),
            lpParameters: PCWSTR(wparams.as_ptr()),
            lpDirectory: wdir.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()),
            nShow: show,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }.map_err(|e| {
            // 0x800704C7 = ERROR_CANCELLED (el usuario rechazó el aviso de UAC)
            if e.code().0 as u32 == 0x8007_04C7 {
                "Elevación cancelada en el aviso de UAC".to_string()
            } else {
                format!("No se pudo elevar: {e}")
            }
        })?;
        Ok(keep_process.then_some(info.hProcess).filter(|h| !h.is_invalid()))
    }

    pub fn open_external(shell_id: &str) -> Result<(), String> {
        let (prog, args) = resolve_shell(shell_id).ok_or("Shell no disponible")?;
        let params = args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
        shell_execute_runas(prog.as_os_str(), &params, SW_SHOWNORMAL.0, false).map(|_| ())
    }

    pub fn spawn_elevated(shell_id: &str, cols: u16, rows: u16) -> Result<(u64, UnboundedReceiver<TermEvent>), String> {
        resolve_shell(shell_id).ok_or_else(|| format!("Shell no disponible: {shell_id}"))?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let base = format!(r"\\.\pipe\kyo-term-{}-{}", std::process::id(), random_hex());
        let out_name = format!("{base}-out");
        let in_name = format!("{base}-in");
        // Desde el punto de vista de la app: "-out" es entrante (salida del shell), "-in" saliente.
        let out_pipe = create_pipe(&out_name, true)?;
        let in_pipe = create_pipe(&in_name, false)?;

        let params = [
            HELPER_FLAG.to_string(),
            base.clone(),
            std::process::id().to_string(),
            cols.to_string(),
            rows.to_string(),
            shell_id.to_string(),
        ]
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");

        // Muestra el aviso de UAC; vuelve cuando el usuario acepta o cancela.
        let hproc = shell_execute_runas(exe.as_os_str(), &params, SW_HIDE.0, true)?
            .ok_or("No se obtuvo el proceso elevado")?;
        let process = Arc::new(OwnedProcess(RawH(hproc.0 as isize)));
        let helper_pid = unsafe { GetProcessId(hproc) };

        // Vigilante: si el helper muere o tarda demasiado, desbloquea ConnectNamedPipe conectándose
        // nosotros mismos (la comprobación de PID hará fallar la conexión).
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let connected = connected.clone();
            let process = process.clone();
            let (o, i) = (out_name.clone(), in_name.clone());
            std::thread::spawn(move || {
                unsafe { WaitForSingleObject(process.0.h(), CONNECT_TIMEOUT_MS) };
                if !connected.load(Ordering::SeqCst) {
                    let _ = std::fs::OpenOptions::new().write(true).open(&o);
                    let _ = std::fs::OpenOptions::new().read(true).open(&i);
                }
            });
        }
        connect_and_verify(&out_pipe, helper_pid)?;
        connect_and_verify(&in_pipe, helper_pid)?;
        connected.store(true, Ordering::SeqCst);

        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = unbounded_channel();
        spawn_reader(Box::new(out_pipe), tx, move || {
            let h = process.0.h();
            unsafe { WaitForSingleObject(h, 5_000) };
            let mut code = 0u32;
            let ok = unsafe { GetExitCodeProcess(h, &mut code) }.is_ok();
            drop(process);
            ok.then_some(code)
        });
        SESSIONS.lock().unwrap().insert(
            id,
            Session {
                writer: Box::new(in_pipe),
                backend: Backend::Elevated,
            },
        );
        Ok((id, rx))
    }

    fn open_client(name: &str, write: bool, server_pid: u32) -> Result<File, String> {
        let mut last = String::new();
        for _ in 0..50 {
            let res = if write {
                std::fs::OpenOptions::new().write(true).open(name)
            } else {
                std::fs::OpenOptions::new().read(true).open(name)
            };
            match res {
                Ok(f) => {
                    let mut pid = 0u32;
                    let h = HANDLE(f.as_raw_handle() as _);
                    unsafe { GetNamedPipeServerProcessId(h, &mut pid) }.map_err(|e| e.to_string())?;
                    if pid != server_pid {
                        return Err("El servidor de la pipe no es Kyo Desktop".into());
                    }
                    return Ok(f);
                }
                Err(e) => {
                    last = e.to_string();
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        Err(last)
    }

    /// Bucle del helper elevado: ConPTY propio + puente por las pipes.
    pub fn run_helper(args: &[String]) -> i32 {
        let parse = || -> Option<(String, u32, u16, u16, String)> {
            Some((
                args.first()?.clone(),
                args.get(1)?.parse().ok()?,
                args.get(2)?.parse().ok()?,
                args.get(3)?.parse().ok()?,
                args.get(4)?.clone(),
            ))
        };
        let Some((base, parent_pid, cols, rows, shell_id)) = parse() else {
            return 2;
        };
        if !base.starts_with(r"\\.\pipe\kyo-term-") {
            return 2;
        }
        let Ok(mut out) = open_client(&format!("{base}-out"), true, parent_pid) else {
            return 3;
        };
        let Ok(mut inp) = open_client(&format!("{base}-in"), false, parent_pid) else {
            return 3;
        };

        let spec = TermSpec::Shell { id: shell_id, elevated: true };
        let fail = |out: &mut File, msg: String| {
            let _ = out.write_all(format!("\r\n\x1b[31m{msg}\x1b[0m\r\n").as_bytes());
            4
        };
        let cmd = match build_command(&spec) {
            Ok(c) => c,
            Err(e) => return fail(&mut out, e),
        };
        let pair = match portable_pty::native_pty_system().openpty(pty_size(cols, rows)) {
            Ok(p) => p,
            Err(e) => return fail(&mut out, e.to_string()),
        };
        let mut child = match pair.slave.spawn_command(cmd) {
            Ok(c) => c,
            Err(e) => return fail(&mut out, e.to_string()),
        };
        drop(pair.slave);
        let (Ok(mut reader), Ok(mut writer)) = (pair.master.try_clone_reader(), pair.master.take_writer()) else {
            let _ = child.kill();
            return 4;
        };
        let mut killer = child.clone_killer();
        let master: SharedMaster = Arc::new(Mutex::new(Some(pair.master)));

        // Salida del shell → app
        let pump_out = std::thread::spawn(move || {
            let mut buf = vec![0u8; 16 * 1024];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || out.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        });

        // App → shell (tramas). EOF = la app cerró la pestaña o terminó: matamos el shell.
        {
            let master = master.clone();
            std::thread::spawn(move || {
                let mut hdr = [0u8; 5];
                loop {
                    if inp.read_exact(&mut hdr).is_err() {
                        break;
                    }
                    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                    if len > 1 << 20 {
                        break;
                    }
                    let mut payload = vec![0u8; len];
                    if inp.read_exact(&mut payload).is_err() {
                        break;
                    }
                    match hdr[0] {
                        FRAME_INPUT => {
                            let _ = writer.write_all(&payload).and_then(|_| writer.flush());
                        }
                        FRAME_RESIZE if len == 4 => {
                            let c = u16::from_le_bytes([payload[0], payload[1]]);
                            let r = u16::from_le_bytes([payload[2], payload[3]]);
                            if let Some(m) = master.lock().unwrap().as_ref() {
                                let _ = m.resize(pty_size(c, r));
                            }
                        }
                        _ => {}
                    }
                }
                let _ = killer.kill();
            });
        }

        let code = child.wait().map(|s| s.exit_code()).unwrap_or(1);
        drop(master.lock().unwrap().take());
        let _ = pump_out.join();
        code as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_config() {
        let cfg = "Host *\n  ForwardAgent no\nHost web prod-db\n  HostName 10.0.0.5\n  User deploy\n  Port 2222\n\nHost git\n HostName=github.com\n";
        let hosts = parse_ssh_config(cfg);
        assert_eq!(hosts.len(), 3);
        assert_eq!(hosts[0].alias.as_deref(), Some("web"));
        assert_eq!(hosts[1].host, "10.0.0.5");
        assert_eq!(hosts[1].port, Some(2222));
        assert_eq!(hosts[2].host, "github.com");
        assert_eq!(hosts[2].user, None);
    }

    #[test]
    fn decodes_utf16_wsl_list() {
        let s = "Ubuntu\r\nDebian\r\n";
        let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(decode_wsl_output(&bytes), s);
    }

    #[test]
    fn rejects_option_injection() {
        let h = SshHost { alias: None, host: "-oProxyCommand=calc".into(), user: None, port: None };
        assert!(validate_ssh_host(&h).is_err());
        let ok = SshHost { alias: None, host: "example.com".into(), user: Some("me".into()), port: Some(22) };
        assert!(validate_ssh_host(&ok).is_ok());
    }
}
