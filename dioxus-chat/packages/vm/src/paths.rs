//! Distribución de carpetas del motor de virtualización.
//!
//! ```text
//! %LOCALAPPDATA%\Kyo\vm\
//! ├─ runtime\qemu\            motor QEMU descargado (qemu-system-x86_64.exe, qemu-img.exe, share\)
//! ├─ images\                  imágenes base oficiales (solo lectura)
//! └─ machines\<id>\
//!    ├─ overlay.qcow2         disco de la VM (overlay sobre la imagen base)
//!    ├─ seed.img              disco cloud-init (CIDATA)
//!    └─ machine.json          especificación de la VM
//! ```

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct VmLayout {
    root: PathBuf,
}

impl VmLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Carpeta por defecto: `%LOCALAPPDATA%\Kyo\vm` (Windows) o `~/.local/share/kyo/vm`.
    pub fn default_root() -> PathBuf {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(dir).join("Kyo").join("vm");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".local").join("share").join("kyo").join("vm");
        }
        std::env::temp_dir().join("kyo-vm")
    }

    pub fn with_default_root() -> Self {
        Self::new(Self::default_root())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn runtime_dir(&self) -> PathBuf {
        self.root.join("runtime").join("qemu")
    }

    pub fn images_dir(&self) -> PathBuf {
        self.root.join("images")
    }

    pub fn machines_dir(&self) -> PathBuf {
        self.root.join("machines")
    }

    pub fn machine(&self, id: &str) -> MachinePaths {
        MachinePaths::new(self.machines_dir().join(id))
    }
}

/// Rutas de los archivos de una máquina concreta.
#[derive(Clone, Debug, PartialEq)]
pub struct MachinePaths {
    pub dir: PathBuf,
    pub overlay: PathBuf,
    pub seed: PathBuf,
    pub spec: PathBuf,
}

impl MachinePaths {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self {
            overlay: dir.join("overlay.qcow2"),
            seed: dir.join("seed.img"),
            spec: dir.join("machine.json"),
            dir,
        }
    }
}
