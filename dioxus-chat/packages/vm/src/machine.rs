//! Ciclo de vida de una máquina virtual: aprovisionar, arrancar, red, apagar.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::cloud_init::{self, CloudInitConfig};
use crate::console_hub::{ConsoleHub, DEFAULT_SCROLLBACK};
use crate::error::{Result, VmError};
use crate::paths::{MachinePaths, VmLayout};
use crate::qemu::{self, Accel, Endpoints, QemuRuntime, NETDEV_ID};
use crate::qmp::QmpClient;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const STDERR_CAP: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Distro {
    Ubuntu,
    Alpine,
}

impl Distro {
    pub fn label(self) -> &'static str {
        match self {
            Distro::Ubuntu => "Ubuntu Server",
            Distro::Alpine => "Alpine Linux",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkMode {
    /// Sin tarjeta de red. Cambiarlo requiere reiniciar la VM.
    Isolated,
    /// Tarjeta virtio en modo usuario (sin puertos reenviados); el cable se conecta o
    /// desconecta en caliente.
    Switchable { enabled_at_boot: bool },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachineSpec {
    /// Identificador `[a-z0-9-]`, usado en rutas y nombres de pipes.
    pub id: String,
    pub name: String,
    pub distro: Distro,
    /// Imagen base oficial (qcow2), de solo lectura.
    pub base_image: PathBuf,
    pub memory_mb: u32,
    pub cpus: u32,
    pub disk_gb: u32,
    pub network: NetworkMode,
    pub username: String,
    pub autologin: bool,
}

impl MachineSpec {
    pub fn validate(&self) -> Result<()> {
        let slug = |s: &str| {
            !s.is_empty()
                && s.len() <= 32
                && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && !s.starts_with('-')
        };
        if !slug(&self.id) {
            return Err(VmError::Config("id inválido (usa a-z, 0-9 y '-')".into()));
        }
        if !slug(&self.username) || self.username == "root" {
            return Err(VmError::Config("nombre de usuario inválido".into()));
        }
        if !(256..=65536).contains(&self.memory_mb) {
            return Err(VmError::Config("memoria fuera de rango (256 MB - 64 GB)".into()));
        }
        if !(1..=64).contains(&self.cpus) {
            return Err(VmError::Config("núcleos fuera de rango (1 - 64)".into()));
        }
        if !(4..=2048).contains(&self.disk_gb) {
            return Err(VmError::Config("disco fuera de rango (4 GB - 2 TB)".into()));
        }
        Ok(())
    }
}

/// Crea la carpeta de la VM, su overlay (si no existe), el seed cloud-init y `machine.json`.
pub async fn provision(
    runtime: &QemuRuntime,
    layout: &VmLayout,
    spec: &MachineSpec,
    password: Option<&str>,
) -> Result<MachinePaths> {
    spec.validate()?;
    if !spec.base_image.is_file() {
        return Err(VmError::Config(format!(
            "no existe la imagen base {}",
            spec.base_image.display()
        )));
    }
    let paths = layout.machine(&spec.id);
    tokio::fs::create_dir_all(&paths.dir).await?;

    if !paths.overlay.exists() {
        runtime.create_overlay(&spec.base_image, &paths.overlay, spec.disk_gb).await?;
    }

    let ci = CloudInitConfig {
        instance_id: format!("kyo-{}", spec.id),
        hostname: spec.id.clone(),
        username: spec.username.clone(),
        password: password.map(str::to_string),
        autologin: spec.autologin,
        distro: spec.distro,
    };
    cloud_init::write_seed_image(&ci, &paths.seed)?;
    tokio::fs::write(&paths.spec, serde_json::to_vec_pretty(spec)?).await?;
    Ok(paths)
}

/// Máquina en ejecución.
pub struct RunningMachine {
    spec: MachineSpec,
    child: Mutex<Child>,
    qmp: QmpClient,
    console: ConsoleHub,
    network_up: AtomicBool,
    stderr: Arc<StdMutex<String>>,
}

impl RunningMachine {
    /// Lanza QEMU, conecta consola y QMP, aplica el estado de red y reanuda la CPU.
    pub async fn start(
        runtime: &QemuRuntime,
        paths: &MachinePaths,
        spec: &MachineSpec,
        accel: Accel,
    ) -> Result<Self> {
        spec.validate()?;
        let endpoints = Endpoints::for_machine(&spec.id);
        let args = qemu::build_args(spec, paths, &endpoints, accel, runtime.firmware_dir().as_deref());

        let mut cmd = qemu::hidden(Command::new(runtime.system_binary()));
        cmd.args(&args)
            .current_dir(runtime.dir())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| VmError::Qemu(format!("no se pudo iniciar QEMU: {e}")))?;

        let stderr = Arc::new(StdMutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let sink = stderr.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while let Ok(n) = pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut s = sink.lock().unwrap();
                    if s.len() < STDERR_CAP {
                        s.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            });
        }

        // QEMU crea los chardevs en orden: primero la consola y luego QMP.
        let connect = async {
            let con = endpoints.console.connect(CONNECT_TIMEOUT).await?;
            let qmp = endpoints.qmp.connect(CONNECT_TIMEOUT).await?;
            Ok::<_, VmError>((con, qmp))
        };
        let (con, qmp_stream) = tokio::select! {
            res = connect => res?,
            status = child.wait() => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let log = stderr.lock().unwrap().clone();
                return Err(VmError::Qemu(format!(
                    "QEMU terminó al arrancar ({}): {}",
                    status.map(|s| s.to_string()).unwrap_or_default(),
                    log.trim()
                )));
            }
        };

        let console = ConsoleHub::spawn(con, DEFAULT_SCROLLBACK);
        let qmp = QmpClient::handshake(qmp_stream).await?;

        let network_up = match spec.network {
            NetworkMode::Isolated => false,
            NetworkMode::Switchable { enabled_at_boot } => {
                if !enabled_at_boot {
                    qmp.set_link(NETDEV_ID, false).await?;
                }
                enabled_at_boot
            }
        };
        qmp.cont().await?;

        Ok(Self {
            spec: spec.clone(),
            child: Mutex::new(child),
            qmp,
            console,
            network_up: AtomicBool::new(network_up),
            stderr,
        })
    }

    pub fn spec(&self) -> &MachineSpec {
        &self.spec
    }

    pub fn console(&self) -> &ConsoleHub {
        &self.console
    }

    pub fn qmp(&self) -> &QmpClient {
        &self.qmp
    }

    pub fn network_enabled(&self) -> bool {
        self.network_up.load(Ordering::SeqCst)
    }

    /// Conecta/desconecta la red sin reiniciar. Falla en modo `Isolated`.
    pub async fn set_network(&self, up: bool) -> Result<()> {
        if self.spec.network == NetworkMode::Isolated {
            return Err(VmError::Unsupported(
                "la VM está en modo aislado; cambia el modo de red y reinicia",
            ));
        }
        self.qmp.set_link(NETDEV_ID, up).await?;
        self.network_up.store(up, Ordering::SeqCst);
        Ok(())
    }

    pub async fn status(&self) -> Result<String> {
        self.qmp.query_status().await
    }

    /// Últimos mensajes de error de QEMU (diagnóstico).
    pub fn stderr_log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// Apagado ordenado por ACPI; si el invitado no responde en `timeout`, se fuerza.
    pub async fn shutdown(&self, timeout: Duration) -> Result<()> {
        let _ = self.qmp.system_powerdown().await;
        let mut child = self.child.lock().await;
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(_) => Ok(()),
            Err(_) => {
                let _ = child.kill().await;
                Ok(())
            }
        }
    }

    /// Apagado inmediato.
    pub async fn kill(&self) {
        let _ = self.qmp.quit().await;
        let mut child = self.child.lock().await;
        if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }

    /// Espera a que QEMU termine (p. ej. el usuario ejecutó `poweroff` dentro de la VM).
    pub async fn wait(&self) {
        let _ = self.child.lock().await.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> MachineSpec {
        MachineSpec {
            id: "dev-1".into(),
            name: "Dev".into(),
            distro: Distro::Ubuntu,
            base_image: "base.img".into(),
            memory_mb: 2048,
            cpus: 2,
            disk_gb: 20,
            network: NetworkMode::Switchable { enabled_at_boot: false },
            username: "kyo".into(),
            autologin: true,
        }
    }

    #[test]
    fn validation_rejects_path_and_pipe_injection() {
        assert!(spec().validate().is_ok());
        for bad in ["../x", "a b", "A", "x,y", "", "-x"] {
            let mut s = spec();
            s.id = bad.into();
            assert!(s.validate().is_err(), "id {bad:?} debería rechazarse");
        }
        let mut s = spec();
        s.username = "root".into();
        assert!(s.validate().is_err());
    }

    #[test]
    fn spec_roundtrips_json() {
        let s = spec();
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<MachineSpec>(&json).unwrap(), s);
    }
}
