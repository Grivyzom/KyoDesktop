//! Ata subprocesos a la vida de Kyo Desktop con un Job Object de Windows.
//!
//! El botón X ya los termina, pero Alt+F4, la barra de tareas, un cuelgue o el Administrador de
//! tareas no pasan por ese código. Con `KILL_ON_JOB_CLOSE`, Windows mata al hijo cuando se cierra
//! el último handle del job, es decir, al morir este proceso por cualquier causa.
//!
//! Solo para servicios internos (go-server): lo que el usuario abre desde Kyo (navegador,
//! instaladores) debe sobrevivir al cierre.

#[cfg(not(windows))]
pub fn bind_to_app_lifetime(_child: &std::process::Child) -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
pub use win::bind_to_app_lifetime;

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Child;
    use std::sync::Mutex;

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        per_process_user_time: i64,
        per_job_user_time: i64,
        limit_flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io_counters: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }

    /// Vive hasta el final del proceso: es Windows quien cierra el handle.
    static APP_JOB: Mutex<Option<OwnedHandle>> = Mutex::new(None);

    /// Hace que Windows termine `child` cuando termine este proceso, sea cual sea la causa.
    pub fn bind_to_app_lifetime(child: &Child) -> io::Result<()> {
        let mut job = APP_JOB.lock().unwrap_or_else(|e| e.into_inner());
        if job.is_none() {
            *job = Some(create_job()?);
        }
        assign(job.as_ref().expect("job recién creado"), child)
    }

    fn create_job() -> io::Result<OwnedHandle> {
        unsafe {
            // Sin atributos: el handle no se hereda, así ningún hijo puede mantener vivo el job.
            let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(raw);
            let mut limits = ExtendedLimits::default();
            limits.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                raw,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &limits as *const ExtendedLimits as *const c_void,
                std::mem::size_of::<ExtendedLimits>() as u32,
            );
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    fn assign(job: &OwnedHandle, child: &Child) -> io::Result<()> {
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        #[test]
        fn cerrar_el_job_termina_al_hijo() {
            let mut child = Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let job = create_job().unwrap();
            assign(&job, &child).unwrap();
            assert!(child.try_wait().unwrap().is_none(), "debe seguir vivo con el job abierto");

            drop(job);
            let start = Instant::now();
            while child.try_wait().unwrap().is_none() {
                if start.elapsed() > Duration::from_secs(5) {
                    let _ = child.kill();
                    panic!("el hijo sobrevivió al cierre del job");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
