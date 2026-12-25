//! Regla de **instancia única** de Kyo Desktop: una sola ventana por sesión de Windows.
//!
//! Dos procesos a la vez competirían por el mismo estado local (`session.json` y el refresh token
//! rotatorio, réplicas de go-server, discos de las VM) y duplicarían sidecar y monitor musical.
//! Si ya hay una instancia, la nueva trae su ventana al frente y termina.
//!
//! El candado es un mutex con nombre: Windows lo libera solo aunque el proceso muera de golpe.

/// Resultado de intentar ser la instancia principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceRole {
    /// No había otra: este proceso conserva el candado hasta terminar.
    Primary,
    /// Ya había otra (y se intentó enfocar su ventana): este proceso debe salir.
    Secondary,
}

/// Fuera de Windows todavía no se aplica la regla.
#[cfg(not(windows))]
pub fn acquire_single_instance(_window_title: &str) -> InstanceRole {
    InstanceRole::Primary
}

#[cfg(windows)]
pub use win::acquire_single_instance;

#[cfg(windows)]
mod win {
    use super::InstanceRole;
    use std::time::{Duration, Instant};
    use windows::core::{w, BOOL, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM,
    };
    use windows::Win32::System::Threading::{
        CreateMutexW, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        MessageBoxW, SetForegroundWindow, ShowWindow, MB_ICONINFORMATION, MB_OK, SW_RESTORE,
    };

    /// `Local\` = por sesión de Windows: otro usuario del equipo puede tener la suya.
    const MUTEX_NAME: PCWSTR = w!("Local\\com.kyo.desktop.single-instance");
    /// Margen para que la otra instancia termine de abrir su ventana, o de cerrarse.
    const WAIT_FOR_OTHER: Duration = Duration::from_secs(10);
    const POLL: Duration = Duration::from_millis(100);

    /// Intenta ser la única instancia. Llamar antes de crear la ventana o lanzar subprocesos.
    pub fn acquire_single_instance(window_title: &str) -> InstanceRole {
        let deadline = Instant::now() + WAIT_FOR_OTHER;
        loop {
            // Se reintenta en cada vuelta: si la otra instancia se estaba cerrando, la relevamos.
            if try_lock(MUTEX_NAME) {
                return InstanceRole::Primary;
            }
            if let Some(hwnd) = find_app_window(window_title) {
                focus(hwnd);
                return InstanceRole::Secondary;
            }
            if Instant::now() >= deadline {
                notify_unresponsive(window_title);
                return InstanceRole::Secondary;
            }
            std::thread::sleep(POLL);
        }
    }

    /// `true` si el mutex es nuestro; el handle se deja abierto a propósito hasta que muera el proceso.
    pub(super) fn try_lock(name: PCWSTR) -> bool {
        unsafe {
            match CreateMutexW(None, false, name) {
                Ok(handle) => {
                    if GetLastError() == ERROR_ALREADY_EXISTS {
                        let _ = CloseHandle(handle);
                        return false;
                    }
                    true
                }
                // Existe, pero lo creó una instancia elevada: también cuenta como abierta.
                Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => false,
                // Un fallo ajeno a la regla no debe impedir abrir la app.
                Err(e) => {
                    eprintln!("[single_instance] No se pudo crear el mutex: {e}");
                    true
                }
            }
        }
    }

    struct Search {
        title: String,
        exe_name: Option<String>,
        found: Option<HWND>,
    }

    /// Ventana visible con nuestro título y de un ejecutable con nuestro nombre (el título solo no
    /// basta: una pestaña del navegador podría llamarse igual).
    fn find_app_window(title: &str) -> Option<HWND> {
        let exe_name = std::env::current_exe()
            .ok()
            .and_then(|p| Some(p.file_name()?.to_string_lossy().to_lowercase()));
        let mut search = Search { title: title.to_string(), exe_name, found: None };
        unsafe {
            // Devuelve error cuando el callback corta la enumeración; el resultado va en `search`.
            let _ = EnumWindows(Some(on_window), LPARAM(&mut search as *mut Search as isize));
        }
        search.found
    }

    unsafe extern "system" fn on_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = &mut *(lparam.0 as *mut Search);
        if !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        if String::from_utf16_lossy(&buf[..len]) != search.title {
            return true.into();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if process_exe_name(pid) != search.exe_name {
            return true.into();
        }
        search.found = Some(hwnd);
        false.into()
    }

    unsafe fn process_exe_name(pid: u32) -> Option<String> {
        let process: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let res =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        res.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
        path.rsplit('\\').next().map(str::to_string)
    }

    fn focus(hwnd: HWND) {
        unsafe {
            // Solo si está minimizada, para no alterar el tamaño que eligió el usuario.
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            // Permitido: el usuario acaba de lanzar este proceso, que tiene derecho al primer plano.
            let _ = SetForegroundWindow(hwnd);
        }
    }

    fn notify_unresponsive(title: &str) {
        let text = HSTRING::from(format!(
            "{title} ya está en ejecución, pero su ventana no responde.\n\n\
             Ciérralo desde el Administrador de tareas y vuelve a abrirlo."
        ));
        unsafe {
            MessageBoxW(None, &text, &HSTRING::from(title), MB_OK | MB_ICONINFORMATION);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn solo_el_primero_obtiene_el_candado() {
            let name = HSTRING::from(format!("Local\\kyo-test-{}", std::process::id()));
            assert!(try_lock(PCWSTR(name.as_ptr())));
            assert!(!try_lock(PCWSTR(name.as_ptr())));
        }
    }
}
