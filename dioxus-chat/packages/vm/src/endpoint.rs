//! Canales locales entre Kyo y QEMU.
//!
//! - **Windows**: named pipes (`\\.\pipe\<nombre>`). QEMU crea el servidor con
//!   `-chardev pipe,path=<nombre>` y Kyo se conecta como cliente.
//! - **Unix** (desarrollo): sockets de dominio Unix con `-chardev socket,server=on`.
//!
//! En ningún caso se abre un puerto TCP: la consola y el control no son accesibles por red.

use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite};

use crate::error::{Result, VmError};

/// Flujo bidireccional asíncrono con tipo borrado.
pub trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}

pub type BoxStream = Box<dyn AsyncStream>;

/// Punto de conexión local identificado por un nombre lógico (p. ej. `kyo-vm-dev-1a2b-con`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    name: String,
}

impl Endpoint {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Ruta del sistema operativo a la que se conecta el cliente.
    pub fn os_path(&self) -> String {
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\{}", self.name)
        }
        #[cfg(not(windows))]
        {
            std::env::temp_dir()
                .join(format!("{}.sock", self.name))
                .to_string_lossy()
                .into_owned()
        }
    }

    /// Especificación `-chardev` de QEMU para este punto, con el `id` indicado.
    pub fn qemu_chardev(&self, id: &str) -> String {
        #[cfg(windows)]
        {
            format!("pipe,id={id},path={}", self.name)
        }
        #[cfg(not(windows))]
        {
            format!(
                "socket,id={id},path={},server=on,wait=on",
                crate::qemu::escape_opt(&self.os_path())
            )
        }
    }

    /// Conecta como cliente, reintentando hasta que QEMU cree el servidor o venza `timeout`.
    pub async fn connect(&self, timeout: Duration) -> Result<BoxStream> {
        let start = Instant::now();
        loop {
            match self.try_connect().await {
                Ok(stream) => return Ok(stream),
                Err(err) if is_retryable(&err) => {}
                Err(err) => return Err(err.into()),
            }
            if start.elapsed() >= timeout {
                return Err(VmError::Timeout("conexión con QEMU"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[cfg(windows)]
    async fn try_connect(&self) -> std::io::Result<BoxStream> {
        use tokio::net::windows::named_pipe::ClientOptions;
        let client = ClientOptions::new().open(self.os_path())?;
        Ok(Box::new(client))
    }

    #[cfg(not(windows))]
    async fn try_connect(&self) -> std::io::Result<BoxStream> {
        let stream = tokio::net::UnixStream::connect(self.os_path()).await?;
        Ok(Box::new(stream))
    }
}

fn is_retryable(err: &std::io::Error) -> bool {
    /// `ERROR_PIPE_BUSY`: el servidor existe pero aún no acepta clientes.
    const ERROR_PIPE_BUSY: i32 = 231;
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    ) || err.raw_os_error() == Some(ERROR_PIPE_BUSY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chardev_uses_logical_name() {
        let ep = Endpoint::new("kyo-vm-test-con");
        let spec = ep.qemu_chardev("con0");
        assert!(spec.starts_with(if cfg!(windows) { "pipe,id=con0," } else { "socket,id=con0," }));
        assert!(spec.contains("kyo-vm-test-con"));
    }

    #[tokio::test]
    async fn connect_times_out_when_no_server() {
        let ep = Endpoint::new(format!("kyo-vm-missing-{}", std::process::id()));
        let res = ep.connect(Duration::from_millis(200)).await;
        assert!(matches!(res, Err(VmError::Timeout(_))));
    }
}
