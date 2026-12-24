//! Estado global compartido de la terminal (VM Ubuntu Server y consolas locales CMD / PowerShell).
//!
//! Vive en el contexto de `App` para que la VM de Ubuntu y las sesiones de PowerShell / CMD
//! sigan activas cuando el usuario navega entre Dashboard, Chat, Bóveda y Terminal.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use dioxus::prelude::*;
use futures_util::StreamExt;
use kyo_vm::{
    check_host, provision, Distro, HostReport, MachineSpec, NetworkMode, QemuRuntime,
    RunningMachine, VmLayout,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::terminal_pty::{LocalPtySession, LocalShellKind};
use crate::transfer_progress::{TransferDirection, TransferProgress, TransferStatus};

pub const UBUNTU_IMAGE_URL: &str =
    "https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img";
pub const UBUNTU_IMAGE_FILENAME: &str = "noble-server-cloudimg-amd64.img";

/// Registro global para garantizar el apagado limpio de procesos al cerrar la aplicación.
static GLOBAL_VM: StdMutex<Option<Arc<RunningMachine>>> = StdMutex::new(None);
static GLOBAL_PTYS: StdMutex<Vec<LocalPtySession>> = StdMutex::new(Vec::new());

/// Modo activo dentro del componente `Terminal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalMode {
    Ubuntu,
    LocalPowerShell,
    LocalCmd,
}

impl TerminalMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ubuntu => "Ubuntu Server",
            Self::LocalPowerShell => "Local · PowerShell",
            Self::LocalCmd => "Local · CMD",
        }
    }
}

/// Ciclo de vida del servidor virtualizado de Ubuntu.
#[derive(Clone, Debug, PartialEq)]
pub enum UbuntuServerStatus {
    Off,
    Starting,
    Running,
    Stopping,
    Error(String),
}

impl UbuntuServerStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Starting | Self::Stopping)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Off => "Apagado",
            Self::Starting => "Iniciando...",
            Self::Running => "Activo",
            Self::Stopping => "Apagando...",
            Self::Error(_) => "Error",
        }
    }
}

/// Preferencias locales del servidor Ubuntu persistidas en `%LOCALAPPDATA%\Kyo\vm\terminal-config.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UbuntuConfig {
    pub qemu_dir: Option<PathBuf>,
    pub ubuntu_image_path: Option<PathBuf>,
    pub memory_mb: u32,
    pub cpus: u32,
    pub disk_gb: u32,
    pub network_at_boot: bool,
    pub username: String,
}

impl Default for UbuntuConfig {
    fn default() -> Self {
        Self {
            qemu_dir: None,
            ubuntu_image_path: None,
            memory_mb: 2048,
            cpus: 2,
            disk_gb: 20,
            network_at_boot: false,
            username: "kyo".to_string(),
        }
    }
}

fn config_file_path() -> PathBuf {
    VmLayout::with_default_root().root().join("terminal-config.json")
}

pub fn load_ubuntu_config() -> UbuntuConfig {
    let path = config_file_path();
    if let Ok(raw) = std::fs::read_to_string(path) {
        if let Ok(cfg) = serde_json::from_str::<UbuntuConfig>(&raw) {
            return cfg;
        }
    }
    UbuntuConfig::default()
}

pub fn save_ubuntu_config(cfg: &UbuntuConfig) {
    let path = config_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_vec_pretty(cfg) {
        let _ = std::fs::write(path, json);
    }
}

/// Localiza el motor QEMU en la carpeta configurada, la carpeta interna de Kyo o rutas estándar de Windows.
pub fn detect_qemu_dir(custom: Option<&Path>) -> Option<PathBuf> {
    let layout = VmLayout::with_default_root();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(c) = custom {
        candidates.push(c.to_path_buf());
    }
    candidates.push(layout.runtime_dir());
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("vm-runtime"));
            candidates.push(parent.join("qemu"));
        }
    }
    #[cfg(windows)]
    {
        candidates.push(PathBuf::from(r"C:\Program Files\qemu"));
        candidates.push(PathBuf::from(r"C:\Program Files (x86)\qemu"));
    }
    if let Ok(path_env) = std::env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for dir in path_env.split(sep).filter(|s| !s.is_empty()) {
            candidates.push(PathBuf::from(dir));
        }
    }

    candidates
        .into_iter()
        .find(|dir| QemuRuntime::locate(dir).is_ok())
}

/// Localiza una imagen de Ubuntu (`.img` o `.qcow2`) en la ruta configurada o en `%LOCALAPPDATA%\Kyo\vm\images`.
pub fn detect_ubuntu_image(custom: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = custom {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    let images_dir = VmLayout::with_default_root().images_dir();
    let preferred = images_dir.join(UBUNTU_IMAGE_FILENAME);
    if preferred.is_file() {
        return Some(preferred);
    }
    if let Ok(entries) = std::fs::read_dir(&images_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    let ext_l = ext.to_ascii_lowercase();
                    if ext_l == "img" || ext_l == "qcow2" {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

/// Contexto reactivo compartido de la terminal y la VM Ubuntu.
#[derive(Clone, Copy)]
pub struct TerminalContext {
    pub mode: Signal<TerminalMode>,
    pub ubuntu_status: Signal<UbuntuServerStatus>,
    pub ubuntu_network: Signal<bool>,
    pub config: Signal<UbuntuConfig>,
    pub host_report: Signal<HostReport>,
    pub download_progress: Signal<Option<TransferProgress>>,
    pub active_vm: Signal<Option<Arc<RunningMachine>>>,
    pub ps_session: Signal<Option<LocalPtySession>>,
    pub cmd_session: Signal<Option<LocalPtySession>>,
}

impl Default for TerminalContext {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalContext {
    pub fn new() -> Self {
        Self {
            mode: Signal::new(TerminalMode::Ubuntu),
            ubuntu_status: Signal::new(UbuntuServerStatus::Off),
            ubuntu_network: Signal::new(false),
            config: Signal::new(load_ubuntu_config()),
            host_report: Signal::new(check_host()),
            download_progress: Signal::new(None),
            active_vm: Signal::new(None),
            ps_session: Signal::new(None),
            cmd_session: Signal::new(None),
        }
    }

    pub fn local_session_for(&self, kind: LocalShellKind) -> Option<LocalPtySession> {
        match kind {
            LocalShellKind::PowerShell => self.ps_session.read().clone(),
            LocalShellKind::Cmd => self.cmd_session.read().clone(),
        }
    }

    pub fn ensure_local_session(
        &mut self,
        kind: LocalShellKind,
        cols: u16,
        rows: u16,
    ) -> Result<LocalPtySession, String> {
        if let Some(existing) = self.local_session_for(kind) {
            if !existing.is_closed() {
                return Ok(existing);
            }
        }
        let session = LocalPtySession::spawn(kind, cols, rows)?;
        if let Ok(mut list) = GLOBAL_PTYS.lock() {
            list.retain(|s| !s.is_closed());
            list.push(session.clone());
        }
        match kind {
            LocalShellKind::PowerShell => self.ps_session.set(Some(session.clone())),
            LocalShellKind::Cmd => self.cmd_session.set(Some(session.clone())),
        }
        Ok(session)
    }

    pub fn restart_local_session(
        &mut self,
        kind: LocalShellKind,
        cols: u16,
        rows: u16,
    ) -> Result<LocalPtySession, String> {
        if let Some(old) = self.local_session_for(kind) {
            old.kill();
        }
        match kind {
            LocalShellKind::PowerShell => self.ps_session.set(None),
            LocalShellKind::Cmd => self.cmd_session.set(None),
        }
        self.ensure_local_session(kind, cols, rows)
    }
}

/// Inicia el servidor Ubuntu en segundo plano usando `kyo-vm`.
pub fn start_ubuntu_server(mut ctx: TerminalContext) {
    if ctx.ubuntu_status.read().is_running() || ctx.ubuntu_status.read().is_busy() {
        return;
    }

    let cfg = ctx.config.read().clone();
    let Some(qemu_dir) = detect_qemu_dir(cfg.qemu_dir.as_deref()) else {
        ctx.ubuntu_status.set(UbuntuServerStatus::Error(
            "No se encontró QEMU. Selecciona la carpeta de QEMU o instálalo en el sistema."
                .to_string(),
        ));
        return;
    };
    let Some(image_path) = detect_ubuntu_image(cfg.ubuntu_image_path.as_deref()) else {
        ctx.ubuntu_status.set(UbuntuServerStatus::Error(
            "No se encontró la imagen de Ubuntu Server. Descárgala o selecciona un archivo .img / .qcow2."
                .to_string(),
        ));
        return;
    };

    let accel = ctx.host_report.read().recommended_accel;
    ctx.ubuntu_status.set(UbuntuServerStatus::Starting);

    spawn(async move {
        let runtime = match QemuRuntime::locate(&qemu_dir) {
            Ok(rt) => rt,
            Err(e) => {
                ctx.ubuntu_status.set(UbuntuServerStatus::Error(e.to_string()));
                return;
            }
        };

        let layout = VmLayout::with_default_root();
        let spec = MachineSpec {
            id: "ubuntu-server".to_string(),
            name: "Ubuntu Server".to_string(),
            distro: Distro::Ubuntu,
            base_image: image_path,
            memory_mb: cfg.memory_mb,
            cpus: cfg.cpus,
            disk_gb: cfg.disk_gb,
            network: NetworkMode::Switchable {
                enabled_at_boot: cfg.network_at_boot,
            },
            username: if cfg.username.trim().is_empty() {
                "kyo".to_string()
            } else {
                cfg.username.trim().to_ascii_lowercase()
            },
            autologin: true,
        };

        let paths = match provision(&runtime, &layout, &spec, Some("kyo")).await {
            Ok(p) => p,
            Err(e) => {
                ctx.ubuntu_status
                    .set(UbuntuServerStatus::Error(format!("Error al preparar VM: {e}")));
                return;
            }
        };

        match RunningMachine::start(&runtime, &paths, &spec, accel).await {
            Ok(vm) => {
                let net_up = vm.network_enabled();
                let vm = Arc::new(vm);
                if let Ok(mut g) = GLOBAL_VM.lock() {
                    *g = Some(vm.clone());
                }
                ctx.active_vm.set(Some(vm.clone()));
                ctx.ubuntu_network.set(net_up);
                ctx.ubuntu_status.set(UbuntuServerStatus::Running);

                // Vigilar terminación espontánea (ej. el usuario ejecutó `poweroff` en Ubuntu).
                spawn(async move {
                    vm.wait().await;
                    if let Ok(mut g) = GLOBAL_VM.lock() {
                        if g.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &vm)) {
                            *g = None;
                        }
                    }
                    let current_is_same = ctx
                        .active_vm
                        .read()
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(cur, &vm));
                    if current_is_same {
                        ctx.active_vm.set(None);
                        ctx.ubuntu_status.set(UbuntuServerStatus::Off);
                    }
                });
            }
            Err(e) => {
                ctx.ubuntu_status
                    .set(UbuntuServerStatus::Error(format!("No se pudo arrancar Ubuntu: {e}")));
            }
        }
    });
}

/// Apaga ordenadamente la VM Ubuntu por ACPI (con límite de 10 s antes de forzar).
pub fn stop_ubuntu_server(mut ctx: TerminalContext) {
    let Some(vm) = ctx.active_vm.read().clone() else {
        ctx.ubuntu_status.set(UbuntuServerStatus::Off);
        return;
    };
    if matches!(*ctx.ubuntu_status.read(), UbuntuServerStatus::Stopping) {
        return;
    }
    ctx.ubuntu_status.set(UbuntuServerStatus::Stopping);

    spawn(async move {
        let _ = vm.shutdown(Duration::from_secs(10)).await;
        if let Ok(mut g) = GLOBAL_VM.lock() {
            *g = None;
        }
        ctx.active_vm.set(None);
        ctx.ubuntu_status.set(UbuntuServerStatus::Off);
    });
}

/// Reinicia la VM Ubuntu (apaga por ACPI y vuelve a arrancar).
pub fn restart_ubuntu_server(mut ctx: TerminalContext) {
    let Some(vm) = ctx.active_vm.read().clone() else {
        start_ubuntu_server(ctx);
        return;
    };
    ctx.ubuntu_status.set(UbuntuServerStatus::Stopping);
    spawn(async move {
        let _ = vm.shutdown(Duration::from_secs(8)).await;
        if let Ok(mut g) = GLOBAL_VM.lock() {
            *g = None;
        }
        ctx.active_vm.set(None);
        ctx.ubuntu_status.set(UbuntuServerStatus::Off);
        start_ubuntu_server(ctx);
    });
}

/// Cambia el enlace de red de Ubuntu en caliente sin reiniciar la VM.
pub fn toggle_ubuntu_network(mut ctx: TerminalContext) {
    let Some(vm) = ctx.active_vm.read().clone() else {
        return;
    };
    let next = !vm.network_enabled();
    spawn(async move {
        if vm.set_network(next).await.is_ok() {
            ctx.ubuntu_network.set(next);
        }
    });
}

/// Descarga la cloud image oficial de Ubuntu 24.04 LTS en `%LOCALAPPDATA%\Kyo\vm\images`.
pub fn download_ubuntu_image(mut ctx: TerminalContext) {
    if ctx
        .download_progress
        .read()
        .as_ref()
        .is_some_and(|p| p.is_active())
    {
        return;
    }

    let images_dir = VmLayout::with_default_root().images_dir();
    let dest = images_dir.join(UBUNTU_IMAGE_FILENAME);
    let part = images_dir.join(format!("{UBUNTU_IMAGE_FILENAME}.part"));

    ctx.download_progress.set(Some(TransferProgress {
        file_id: "ubuntu-24.04".to_string(),
        file_name: UBUNTU_IMAGE_FILENAME.to_string(),
        direction: TransferDirection::Download,
        status: TransferStatus::Active,
        transferred_bytes: 0,
        total_bytes: None,
        message: Some("Conectando con cloud-images.ubuntu.com...".to_string()),
    }));

    spawn(async move {
        if let Err(e) = tokio::fs::create_dir_all(&images_dir).await {
            ctx.download_progress.set(Some(TransferProgress {
                file_id: "ubuntu-24.04".to_string(),
                file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                direction: TransferDirection::Download,
                status: TransferStatus::Error,
                transferred_bytes: 0,
                total_bytes: None,
                message: Some(format!("No se pudo crear carpeta de imágenes: {e}")),
            }));
            return;
        }

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(45))
            .min_tls_version(reqwest::tls::Version::TLS_1_2)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let resp = match client.get(UBUNTU_IMAGE_URL).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                ctx.download_progress.set(Some(TransferProgress {
                    file_id: "ubuntu-24.04".to_string(),
                    file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                    direction: TransferDirection::Download,
                    status: TransferStatus::Error,
                    transferred_bytes: 0,
                    total_bytes: None,
                    message: Some(format!("El servidor respondió HTTP {}", r.status())),
                }));
                return;
            }
            Err(e) => {
                ctx.download_progress.set(Some(TransferProgress {
                    file_id: "ubuntu-24.04".to_string(),
                    file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                    direction: TransferDirection::Download,
                    status: TransferStatus::Error,
                    transferred_bytes: 0,
                    total_bytes: None,
                    message: Some(format!("Error de conexión: {e}")),
                }));
                return;
            }
        };

        let total = resp.content_length();
        let mut file = match tokio::fs::File::create(&part).await {
            Ok(f) => f,
            Err(e) => {
                ctx.download_progress.set(Some(TransferProgress {
                    file_id: "ubuntu-24.04".to_string(),
                    file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                    direction: TransferDirection::Download,
                    status: TransferStatus::Error,
                    transferred_bytes: 0,
                    total_bytes: total,
                    message: Some(format!("Error al crear archivo temporal: {e}")),
                }));
                return;
            }
        };

        let mut downloaded: u64 = 0;
        let mut last_ui_bytes: u64 = 0;
        let mut stream = resp.bytes_stream();

        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => {
                    if let Err(e) = file.write_all(&chunk).await {
                        let _ = tokio::fs::remove_file(&part).await;
                        ctx.download_progress.set(Some(TransferProgress {
                            file_id: "ubuntu-24.04".to_string(),
                            file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                            direction: TransferDirection::Download,
                            status: TransferStatus::Error,
                            transferred_bytes: downloaded,
                            total_bytes: total,
                            message: Some(format!("Error escribiendo disco: {e}")),
                        }));
                        return;
                    }
                    downloaded += chunk.len() as u64;
                    if downloaded - last_ui_bytes >= 512 * 1024 {
                        last_ui_bytes = downloaded;
                        ctx.download_progress.set(Some(TransferProgress {
                            file_id: "ubuntu-24.04".to_string(),
                            file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                            direction: TransferDirection::Download,
                            status: TransferStatus::Active,
                            transferred_bytes: downloaded,
                            total_bytes: total,
                            message: Some("Descargando imagen oficial de Ubuntu 24.04 LTS...".to_string()),
                        }));
                    }
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&part).await;
                    ctx.download_progress.set(Some(TransferProgress {
                        file_id: "ubuntu-24.04".to_string(),
                        file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                        direction: TransferDirection::Download,
                        status: TransferStatus::Error,
                        transferred_bytes: downloaded,
                        total_bytes: total,
                        message: Some(format!("Descarga interrumpida: {e}")),
                    }));
                    return;
                }
            }
        }

        let _ = file.flush().await;
        drop(file);
        if let Err(e) = tokio::fs::rename(&part, &dest).await {
            ctx.download_progress.set(Some(TransferProgress {
                file_id: "ubuntu-24.04".to_string(),
                file_name: UBUNTU_IMAGE_FILENAME.to_string(),
                direction: TransferDirection::Download,
                status: TransferStatus::Error,
                transferred_bytes: downloaded,
                total_bytes: total,
                message: Some(format!("No se pudo finalizar archivo: {e}")),
            }));
            return;
        }

        let mut next_cfg = ctx.config.read().clone();
        next_cfg.ubuntu_image_path = Some(dest.clone());
        save_ubuntu_config(&next_cfg);
        ctx.config.set(next_cfg);
        if matches!(*ctx.ubuntu_status.read(), UbuntuServerStatus::Error(_)) {
            ctx.ubuntu_status.set(UbuntuServerStatus::Off);
        }

        ctx.download_progress.set(Some(TransferProgress {
            file_id: "ubuntu-24.04".to_string(),
            file_name: UBUNTU_IMAGE_FILENAME.to_string(),
            direction: TransferDirection::Download,
            status: TransferStatus::Completed,
            transferred_bytes: downloaded,
            total_bytes: Some(downloaded),
            message: Some("Imagen Ubuntu 24.04 lista para activar el servidor.".to_string()),
        }));
    });
}

/// Apaga las sesiones de terminal locales y la VM Ubuntu al cerrar la aplicación.
pub fn shutdown_all_terminal_processes() {
    if let Ok(mut ptys) = GLOBAL_PTYS.lock() {
        for pty in ptys.drain(..) {
            pty.kill();
        }
    }
    if let Ok(mut vm_guard) = GLOBAL_VM.lock() {
        if let Some(vm) = vm_guard.take() {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(async move {
                    let _ = vm.shutdown(Duration::from_secs(3)).await;
                });
            }
        }
    }
}
