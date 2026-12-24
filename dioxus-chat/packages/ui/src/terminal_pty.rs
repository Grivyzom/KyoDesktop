//! Sesiones de terminal local (PowerShell y CMD en Windows) mediante PTY nativo (ConPTY).
//!
//! Usa `portable-pty` para ofrecer un pseudoterminal real (colores ANSI, historial, autocompletado,
//! Ctrl+C, redimensionado) sin abrir ninguna ventana de consola externa.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::broadcast;

const MAX_SCROLLBACK: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocalShellKind {
    PowerShell,
    Cmd,
}

impl LocalShellKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::PowerShell => "PowerShell",
            Self::Cmd => "CMD",
        }
    }

    pub fn program(self) -> &'static str {
        #[cfg(windows)]
        {
            match self {
                Self::PowerShell => "powershell.exe",
                Self::Cmd => "cmd.exe",
            }
        }
        #[cfg(not(windows))]
        {
            match self {
                Self::PowerShell => "pwsh",
                Self::Cmd => "sh",
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum TerminalStreamEvent {
    Output(Arc<[u8]>),
    Closed,
}

#[derive(Clone)]
pub struct LocalPtySession {
    kind: LocalShellKind,
    cwd: PathBuf,
    scrollback: Arc<Mutex<VecDeque<u8>>>,
    tx: broadcast::Sender<TerminalStreamEvent>,
    input_tx: std_mpsc::Sender<Vec<u8>>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    killer: Arc<Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>>,
    closed: Arc<AtomicBool>,
}

impl LocalPtySession {
    pub fn spawn(kind: LocalShellKind, cols: u16, rows: u16) -> Result<Self, String> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(8),
                cols: cols.max(20),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("No se pudo inicializar ConPTY: {e}"))?;

        let cwd = default_local_cwd();
        let mut cmd = CommandBuilder::new(kind.program());
        if kind == LocalShellKind::PowerShell {
            cmd.arg("-NoLogo");
        }
        cmd.cwd(&cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("No se pudo iniciar {}: {e}", kind.program()))?;
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("No se pudo abrir lector PTY: {e}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("No se pudo abrir escritor PTY: {e}"))?;

        let scrollback = Arc::new(Mutex::new(VecDeque::with_capacity(64 * 1024)));
        let (tx, _) = broadcast::channel(1024);
        let (input_tx, input_rx) = std_mpsc::channel::<Vec<u8>>();
        let closed = Arc::new(AtomicBool::new(false));
        let killer_arc = Arc::new(Mutex::new(Some(killer)));

        // Hilo de lectura del PTY -> historial + broadcast.
        let sb_r = scrollback.clone();
        let tx_r = tx.clone();
        let closed_r = closed.clone();
        std::thread::Builder::new()
            .name(format!("kyo-pty-read-{}", kind.label()))
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = &buf[..n];
                            let mut guard = sb_r.lock().unwrap();
                            guard.extend(chunk.iter().copied());
                            if guard.len() > MAX_SCROLLBACK {
                                let excess = guard.len() - MAX_SCROLLBACK;
                                guard.drain(..excess);
                            }
                            let _ = tx_r.send(TerminalStreamEvent::Output(Arc::from(chunk)));
                        }
                    }
                }
                closed_r.store(true, Ordering::SeqCst);
                let _ = tx_r.send(TerminalStreamEvent::Closed);
                let _ = child.wait();
            })
            .map_err(|e| format!("No se pudo crear hilo lector PTY: {e}"))?;

        // Hilo de escritura hacia el PTY.
        std::thread::Builder::new()
            .name(format!("kyo-pty-write-{}", kind.label()))
            .spawn(move || {
                while let Ok(bytes) = input_rx.recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("No se pudo crear hilo escritor PTY: {e}"))?;

        Ok(Self {
            kind,
            cwd,
            scrollback,
            tx,
            input_tx,
            master: Arc::new(Mutex::new(pair.master)),
            killer: killer_arc,
            closed,
        })
    }

    pub fn kind(&self) -> LocalShellKind {
        self.kind
    }

    pub fn cwd(&self) -> &PathBuf {
        &self.cwd
    }

    pub fn subscribe(&self) -> (Vec<u8>, broadcast::Receiver<TerminalStreamEvent>) {
        let guard = self.scrollback.lock().unwrap();
        let snapshot: Vec<u8> = guard.iter().copied().collect();
        let rx = self.tx.subscribe();
        drop(guard);
        (snapshot, rx)
    }

    pub fn write(&self, data: Vec<u8>) -> bool {
        self.input_tx.send(data).is_ok()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Ok(master) = self.master.lock() {
            let _ = master.resize(PtySize {
                rows: rows.max(4),
                cols: cols.max(10),
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn kill(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.killer.lock() {
            if let Some(mut killer) = guard.take() {
                let _ = killer.kill();
            }
        }
    }
}

fn default_local_cwd() -> PathBuf {
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(val) = std::env::var(var) {
            let p = PathBuf::from(val);
            if p.is_dir() {
                return p;
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn run_shell_probe(kind: LocalShellKind, command: &[u8], marker: &str, secs: u64) {
        let session = LocalPtySession::spawn(kind, 80, 24).unwrap();
        let (_, mut rx) = session.subscribe();
        assert!(session.write(command.to_vec()));

        let mut collected = String::new();
        let mut answered_dsr = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
                Ok(Ok(TerminalStreamEvent::Output(bytes))) => {
                    let chunk = String::from_utf8_lossy(&bytes);
                    collected.push_str(&chunk);
                    if !answered_dsr && collected.contains("\x1b[6n") {
                        answered_dsr = true;
                        let _ = session.write(b"\x1b[1;1R".to_vec());
                    }
                    if collected.contains(marker) {
                        break;
                    }
                }
                Ok(Ok(TerminalStreamEvent::Closed)) => break,
                _ => {}
            }
        }
        session.kill();
        assert!(collected.contains(marker), "salida recibida: {collected:?}");
    }

    #[tokio::test]
    async fn local_cmd_executes_command_and_closes() {
        run_shell_probe(LocalShellKind::Cmd, b"echo KYO_CMD_OK\r\nexit\r\n", "KYO_CMD_OK", 10).await;
    }

    #[tokio::test]
    async fn local_powershell_executes_command_and_closes() {
        run_shell_probe(
            LocalShellKind::PowerShell,
            b"Write-Output 'KYO_PS_OK'\r\nexit\r\n",
            "KYO_PS_OK",
            15,
        )
        .await;
    }
}
