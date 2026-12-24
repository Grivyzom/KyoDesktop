//! Localización del motor QEMU y construcción de su línea de comandos.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::endpoint::Endpoint;
use crate::error::{Result, VmError};
use crate::machine::{MachineSpec, NetworkMode};
use crate::paths::MachinePaths;

/// Bandera de Windows para que QEMU/qemu-img no abran una consola.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Id del backend de red en QEMU (usado por `set_link`).
pub const NETDEV_ID: &str = "net0";

/// Acelerador de CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Accel {
    /// Windows Hypervisor Platform (rápido). Si falla, QEMU recurre a TCG.
    Whpx,
    /// KVM (hosts Linux de desarrollo). Si falla, QEMU recurre a TCG.
    Kvm,
    /// Emulación por software: siempre disponible, 5-20x más lenta.
    Tcg,
}

impl Accel {
    fn args(self) -> Vec<String> {
        let v: &[&str] = match self {
            Accel::Whpx => &["-accel", "whpx,kernel-irqchip=off", "-accel", "tcg"],
            Accel::Kvm => &["-accel", "kvm", "-cpu", "host", "-accel", "tcg"],
            Accel::Tcg => &["-accel", "tcg", "-cpu", "max"],
        };
        v.iter().map(|s| s.to_string()).collect()
    }
}

/// Motor QEMU instalado en una carpeta concreta.
#[derive(Clone, Debug)]
pub struct QemuRuntime {
    dir: PathBuf,
}

impl QemuRuntime {
    /// Valida que la carpeta contenga `qemu-system-x86_64` y `qemu-img`.
    pub fn locate(dir: impl Into<PathBuf>) -> Result<Self> {
        let rt = Self { dir: dir.into() };
        for bin in [rt.system_binary(), rt.img_binary()] {
            if !bin.is_file() {
                return Err(VmError::Qemu(format!("no se encontró {}", bin.display())));
            }
        }
        Ok(rt)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn system_binary(&self) -> PathBuf {
        self.dir.join(exe("qemu-system-x86_64"))
    }

    pub fn img_binary(&self) -> PathBuf {
        self.dir.join(exe("qemu-img"))
    }

    /// Carpeta de firmware (SeaBIOS, etc.) si viene junto al binario.
    pub fn firmware_dir(&self) -> Option<PathBuf> {
        let share = self.dir.join("share");
        share.is_dir().then_some(share)
    }

    /// Primera línea de `qemu-system-x86_64 --version`.
    pub async fn version(&self) -> Result<String> {
        let out = hidden(Command::new(self.system_binary()))
            .arg("--version")
            .output()
            .await?;
        Ok(String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").to_string())
    }

    /// Crea un disco qcow2 que usa `base` como imagen de respaldo de solo lectura.
    pub async fn create_overlay(&self, base: &Path, overlay: &Path, size_gb: u32) -> Result<()> {
        let base = std::path::absolute(base)?;
        let out = hidden(Command::new(self.img_binary()))
            .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
            .arg(&base)
            .arg(overlay)
            .arg(format!("{size_gb}G"))
            .output()
            .await?;
        if !out.status.success() {
            return Err(VmError::Qemu(format!(
                "qemu-img create falló: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }
}

/// Canales locales de una ejecución concreta.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub console: Endpoint,
    pub qmp: Endpoint,
}

impl Endpoints {
    /// Nombres únicos por arranque para no chocar con un QEMU huérfano.
    pub fn for_machine(id: &str) -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32);
        let base = format!("kyo-vm-{id}-{nonce:x}");
        Self {
            console: Endpoint::new(format!("{base}-con")),
            qmp: Endpoint::new(format!("{base}-qmp")),
        }
    }
}

/// Construye los argumentos de `qemu-system-x86_64`.
///
/// La VM arranca **en pausa** (`-S`): Kyo se conecta a la consola y a QMP, aplica el estado de
/// red inicial y después ejecuta `cont`. Así no se pierde salida ni hay una ventana con red.
pub fn build_args(
    spec: &MachineSpec,
    paths: &MachinePaths,
    endpoints: &Endpoints,
    accel: Accel,
    firmware_dir: Option<&Path>,
) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));

    push(&["-name", &format!("kyo-{}", spec.id)]);
    push(&["-nodefaults", "-no-user-config", "-machine", "q35", "-display", "none"]);
    push(&["-m", &spec.memory_mb.to_string(), "-smp", &spec.cpus.to_string()]);
    push(&["-rtc", "base=utc"]);

    // Consola serie (ttyS0) y monitor QMP por canales locales.
    push(&["-chardev", &endpoints.console.qemu_chardev("con0"), "-serial", "chardev:con0"]);
    push(&["-chardev", &endpoints.qmp.qemu_chardev("qmp0"), "-mon", "chardev=qmp0,mode=control"]);

    // Discos: overlay de la VM + seed cloud-init de solo lectura.
    push(&[
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap",
            escape_opt(&paths.overlay.to_string_lossy())
        ),
    ]);
    push(&[
        "-drive",
        &format!(
            "file={},if=virtio,format=raw,readonly=on",
            escape_opt(&paths.seed.to_string_lossy())
        ),
    ]);
    push(&["-device", "virtio-rng-pci"]);

    match spec.network {
        NetworkMode::Isolated => push(&["-nic", "none"]),
        NetworkMode::Switchable { .. } => push(&[
            "-netdev",
            &format!("user,id={NETDEV_ID}"),
            "-device",
            &format!("virtio-net-pci,netdev={NETDEV_ID},id=nic0"),
        ]),
    }

    if let Some(fw) = firmware_dir {
        push(&["-L", &fw.to_string_lossy()]);
    }

    a.extend(accel.args());
    a.push("-S".into());
    a
}

/// Escapa comas en valores de opciones QEMU (`,` → `,,`).
pub fn escape_opt(value: &str) -> String {
    value.replace(',', ",,")
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Configura un `Command` para que no muestre ventana y no herede stdin.
pub(crate) fn hidden(mut cmd: Command) -> Command {
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::Distro;

    fn spec(network: NetworkMode) -> MachineSpec {
        MachineSpec {
            id: "dev".into(),
            name: "Dev".into(),
            distro: Distro::Ubuntu,
            base_image: "base.img".into(),
            memory_mb: 2048,
            cpus: 2,
            disk_gb: 20,
            network,
            username: "kyo".into(),
            autologin: true,
        }
    }

    fn joined(args: &[String]) -> String {
        args.join(" ")
    }

    #[test]
    fn switchable_network_and_paused_start() {
        let paths = MachinePaths::new("C:/vm,odd/dev");
        let eps = Endpoints::for_machine("dev");
        let args = build_args(&spec(NetworkMode::Switchable { enabled_at_boot: false }), &paths, &eps, Accel::Whpx, None);
        let s = joined(&args);
        assert!(s.contains("-netdev user,id=net0"));
        assert!(s.contains("virtio-net-pci,netdev=net0"));
        assert!(s.contains("whpx,kernel-irqchip=off"));
        assert!(s.contains("C:/vm,,odd/dev"), "las comas deben escaparse: {s}");
        assert_eq!(args.last().unwrap(), "-S");
        assert!(!s.contains("tcp"), "nunca debe exponerse un puerto TCP");
    }

    #[test]
    fn isolated_network_has_no_nic() {
        let paths = MachinePaths::new("vm/dev");
        let args = build_args(&spec(NetworkMode::Isolated), &paths, &Endpoints::for_machine("dev"), Accel::Tcg, None);
        let s = joined(&args);
        assert!(s.contains("-nic none"));
        assert!(!s.contains("-netdev"));
        assert!(s.contains("-cpu max"));
    }
}
