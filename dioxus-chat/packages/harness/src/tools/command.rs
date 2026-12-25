use super::{parse, text, truncate_middle, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::permission::Risk;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 1800;
const KEEP_BYTES: usize = 256 * 1024;

pub struct RunCommand;

#[derive(Deserialize)]
struct CommandInput {
    command: String,
    timeout_seconds: Option<u64>,
}

#[async_trait]
impl Tool for RunCommand {
    fn spec(&self) -> ToolSpec {
        let shell = if cfg!(windows) { "Windows PowerShell 5.1 (sin `&&`; usa `;`)" } else { "sh" };
        ToolSpec {
            name: "run_command".into(),
            description: format!(
                "Ejecuta un comando con {shell} en la carpeta de trabajo y devuelve su salida y código de \
                 salida. No hay entrada interactiva, y cada llamada empieza en un proceso nuevo. Para leer, \
                 buscar o editar archivos usa las herramientas dedicadas."
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_seconds": {
                        "type": "integer",
                        "description": format!("Por defecto {DEFAULT_TIMEOUT}; máximo {MAX_TIMEOUT}")
                    }
                },
                "required": ["command"]
            }),
        }
    }
    fn risk(&self, _: &Value, _: &ToolContext) -> Risk {
        Risk::Execute
    }
    fn summary(&self, input: &Value) -> String {
        text(input, "command").to_string()
    }
    fn grant_key(&self, input: &Value, _: &ToolContext) -> String {
        format!("run_command:{}", text(input, "command"))
    }
    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let input: CommandInput = match parse(input) {
            Ok(i) => i,
            Err(e) => return ToolOutput::error(e),
        };
        let secs = input.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT);
        let mut command = shell(&input.command);
        command
            .current_dir(ctx.workspace.display_root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Las credenciales de la app no se heredan.
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_uppercase();
            if upper.starts_with("ANTHROPIC_") || upper.starts_with("KYO_") {
                command.env_remove(&name);
            }
        }
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => return ToolOutput::error(format!("No se pudo iniciar el comando: {e}")),
        };
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let mut tree = ProcessTree::new(child);
        let mut out = Capture::default();
        let mut err = Capture::default();
        let finished = tokio::time::timeout(Duration::from_secs(secs), async {
            tokio::join!(out.read(stdout), err.read(stderr));
            tree.child.wait().await
        })
        .await;

        let mut body = out.text();
        let err = err.text();
        if !err.trim().is_empty() {
            body.push_str(&format!("\n[stderr]\n{err}"));
        }
        let body = truncate_middle(body.trim(), super::MAX_OUTPUT_CHARS - 200);
        match finished {
            Err(_) => ToolOutput::error(format!("[detenido tras {secs} s]\n{body}")),
            Ok(Err(e)) => ToolOutput::error(format!("Falló la espera del comando: {e}\n{body}")),
            Ok(Ok(status)) => {
                let code = status.code().map_or("desconocido".into(), |c| c.to_string());
                ToolOutput { content: format!("[código de salida: {code}]\n{body}"), is_error: !status.success() }
            }
        }
    }
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let mut c = Command::new(format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe"));
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; $ProgressPreference = 'SilentlyContinue'\n\
         {command}\n\
         $kyoOk = $?; if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; if (-not $kyoOk) {{ exit 1 }}; exit 0"
    );
    c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &script]);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

#[cfg(not(windows))]
fn shell(command: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", command]);
    c.process_group(0);
    c
}

/// Procesos en marcha, para poder terminarlos al cerrar la app.
static RUNNING: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// Termina todos los comandos en marcha y sus descendientes.
pub fn kill_running_commands() {
    let pids = std::mem::take(&mut *RUNNING.lock().unwrap());
    pids.into_iter().for_each(kill_tree);
}

/// Al soltarlo termina el proceso y sus descendientes (cancelación o tiempo agotado).
struct ProcessTree {
    child: Child,
    pid: Option<u32>,
}

impl ProcessTree {
    fn new(child: Child) -> Self {
        let pid = child.id();
        RUNNING.lock().unwrap().extend(pid);
        Self { child, pid }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        RUNNING.lock().unwrap().retain(|p| Some(*p) != self.pid);
        // `id()` es `None` si ya terminó: su PID podría ser ya de otro proceso.
        if let Some(pid) = self.child.id() {
            kill_tree(pid);
        }
    }
}

fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .creation_flags(0x0800_0000)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill").args(["-9", &format!("-{pid}")]).status();
    }
}

/// Guarda el principio y el final de la salida sin crecer sin límite.
#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    dropped: usize,
}

impl Capture {
    async fn read(&mut self, stream: Option<impl AsyncRead + Unpin>) {
        let Some(mut stream) = stream else { return };
        let mut buf = [0u8; 8192];
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let to_head = n.min(KEEP_BYTES - self.head.len());
            self.head.extend_from_slice(&buf[..to_head]);
            self.tail.extend(&buf[to_head..n]);
            let excess = self.tail.len().saturating_sub(KEEP_BYTES);
            self.tail.drain(..excess);
            self.dropped += excess;
        }
    }

    fn text(&mut self) -> String {
        let mut bytes = std::mem::take(&mut self.head);
        if self.dropped > 0 {
            bytes.extend(format!("\n[… {} bytes omitidos …]\n", self.dropped).bytes());
        }
        bytes.extend(self.tail.drain(..));
        String::from_utf8_lossy(&bytes).into_owned()
    }
}
