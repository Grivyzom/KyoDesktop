//! # kyo-vm
//!
//! Motor de virtualización **local y privado** de Kyo Desktop.
//!
//! - Ejecuta máquinas Linux (Ubuntu / Alpine) con QEMU, acelerado por WHPX en Windows.
//! - Consola y control (QMP) viajan solo por *named pipes* locales: no se abre ningún puerto TCP.
//! - La red del invitado se puede activar/desactivar en caliente (QMP `set_link`).
//! - La consola se reparte a varios clientes mediante [`ConsoleHub`] (UI de escritorio hoy,
//!   consola web en el futuro).
//!
//! Este crate no depende de Dioxus: la UI lo consume a través de su API asíncrona.

pub mod cloud_init;
pub mod console_hub;
pub mod endpoint;
pub mod error;
pub mod host_check;
pub mod machine;
pub mod paths;
pub mod qemu;
pub mod qmp;

pub use console_hub::{ConsoleEvent, ConsoleHub};
pub use error::{Result, VmError};
pub use host_check::{check_host, HostReport};
pub use machine::{provision, Distro, MachineSpec, NetworkMode, RunningMachine};
pub use paths::{MachinePaths, VmLayout};
pub use qemu::{Accel, QemuRuntime};
pub use qmp::{QmpClient, QmpEvent};
