//! Diagnóstico de la capacidad de virtualización del equipo.
//!
//! En Windows se carga `WinHvPlatform.dll` **dinámicamente** (solo desde System32): si la
//! característica "Plataforma del hipervisor de Windows" no está activada la DLL no existe, y
//! enlazarla de forma estática impediría arrancar Kyo.

use serde::Serialize;

use crate::qemu::Accel;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HostReport {
    /// Hay aceleración por hardware disponible (WHPX en Windows, KVM en Linux).
    pub hw_accel_available: bool,
    /// Acelerador recomendado para lanzar QEMU.
    pub recommended_accel: Accel,
    /// Explicación legible para mostrar al usuario.
    pub detail: String,
}

pub fn check_host() -> HostReport {
    imp::check()
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{s, w};
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    /// `WHvCapabilityCodeHypervisorPresent`
    const WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT: i32 = 0;

    type WHvGetCapabilityFn = unsafe extern "system" fn(
        code: i32,
        buffer: *mut core::ffi::c_void,
        size: u32,
        written: *mut u32,
    ) -> i32;

    pub fn check() -> HostReport {
        let tcg = |detail: &str| HostReport {
            hw_accel_available: false,
            recommended_accel: Accel::Tcg,
            detail: detail.to_string(),
        };

        // SAFETY: llamadas Win32 documentadas; la DLL se libera antes de salir.
        unsafe {
            let Ok(module) =
                LoadLibraryExW(w!("WinHvPlatform.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            else {
                return tcg(
                    "La \"Plataforma del hipervisor de Windows\" no está activada. Actívala en \
                     \"Activar o desactivar las características de Windows\" y reinicia para \
                     obtener máxima velocidad. Mientras tanto se usará emulación (más lenta).",
                );
            };

            let report = match GetProcAddress(module, s!("WHvGetCapability")) {
                None => tcg("WinHvPlatform.dll no expone WHvGetCapability; se usará emulación."),
                Some(proc_addr) => {
                    let get_cap: WHvGetCapabilityFn = std::mem::transmute(proc_addr);
                    let mut buffer = [0u64; 16];
                    let mut written = 0u32;
                    let hr = get_cap(
                        WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT,
                        buffer.as_mut_ptr().cast(),
                        std::mem::size_of_val(&buffer) as u32,
                        &mut written,
                    );
                    let present = hr >= 0 && (buffer[0] as u32) != 0;
                    if present {
                        HostReport {
                            hw_accel_available: true,
                            recommended_accel: Accel::Whpx,
                            detail: "Aceleración por hardware disponible (WHPX).".into(),
                        }
                    } else {
                        tcg(
                            "El hipervisor de Windows no está activo (¿virtualización desactivada \
                             en la BIOS/UEFI?). Se usará emulación (más lenta).",
                        )
                    }
                }
            };

            let _ = FreeLibrary(module);
            report
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn check() -> HostReport {
        if std::path::Path::new("/dev/kvm").exists() {
            HostReport {
                hw_accel_available: true,
                recommended_accel: Accel::Kvm,
                detail: "Aceleración por hardware disponible (KVM).".into(),
            }
        } else {
            HostReport {
                hw_accel_available: false,
                recommended_accel: Accel::Tcg,
                detail: "KVM no disponible; se usará emulación (más lenta).".into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn check_host_does_not_panic() {
        let report = super::check_host();
        assert!(!report.detail.is_empty());
    }
}
