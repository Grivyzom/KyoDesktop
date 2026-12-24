//! Spike F0: arranca una VM Linux con QEMU y conecta la consola a esta terminal.
//!
//! ```text
//! cargo run -p kyo-vm --example spike -- --qemu "C:\Program Files\qemu" --image noble-server-cloudimg-amd64.img
//!     [--distro ubuntu|alpine] [--id spike] [--mem 2048] [--cpus 2] [--net] [--isolated] [--password kyo]
//! ```
//!
//! Órdenes locales (escríbelas como una línea propia):
//! - `:net on` / `:net off`  conecta o desconecta la red en caliente
//! - `:status`               estado de la VM según QMP
//! - `:quit`                 apagado ACPI ordenado (fuerza a los 20 s)

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use kyo_vm::{
    check_host, provision, ConsoleEvent, Distro, MachineSpec, NetworkMode, QemuRuntime,
    RunningMachine, VmLayout,
};
use tokio::io::{AsyncBufReadExt, BufReader};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let qemu_dir = arg(&args, "--qemu").ok_or("falta --qemu <carpeta de QEMU>")?;
    let image = PathBuf::from(arg(&args, "--image").ok_or("falta --image <cloud image qcow2>")?);
    let distro = match arg(&args, "--distro").as_deref() {
        Some("alpine") => Distro::Alpine,
        _ => Distro::Ubuntu,
    };
    let network = if args.iter().any(|a| a == "--isolated") {
        NetworkMode::Isolated
    } else {
        NetworkMode::Switchable { enabled_at_boot: args.iter().any(|a| a == "--net") }
    };

    let host = check_host();
    eprintln!("[kyo-vm] host: {}", host.detail);

    let runtime = QemuRuntime::locate(&qemu_dir)?;
    eprintln!("[kyo-vm] {}", runtime.version().await?);

    let layout = VmLayout::with_default_root();
    let spec = MachineSpec {
        id: arg(&args, "--id").unwrap_or_else(|| "spike".into()),
        name: "Spike".into(),
        distro,
        base_image: std::path::absolute(&image)?,
        memory_mb: arg(&args, "--mem").and_then(|v| v.parse().ok()).unwrap_or(2048),
        cpus: arg(&args, "--cpus").and_then(|v| v.parse().ok()).unwrap_or(2),
        disk_gb: 20,
        network,
        username: "kyo".into(),
        autologin: true,
    };
    let password = arg(&args, "--password").unwrap_or_else(|| "kyo".into());

    let paths = provision(&runtime, &layout, &spec, Some(&password)).await?;
    eprintln!("[kyo-vm] VM en {}", paths.dir.display());

    let started = std::time::Instant::now();
    let vm = RunningMachine::start(&runtime, &paths, &spec, host.recommended_accel).await?;
    eprintln!(
        "[kyo-vm] QEMU iniciado en {:?}; red {}. Escribe :quit para apagar.",
        started.elapsed(),
        if vm.network_enabled() { "ACTIVADA" } else { "desactivada" }
    );

    let (history, mut rx) = vm.console().subscribe();
    std::io::stdout().write_all(&history)?;
    tokio::spawn(async move {
        let mut out = std::io::stdout();
        while let Ok(ev) = rx.recv().await {
            match ev {
                ConsoleEvent::Output(bytes) => {
                    let _ = out.write_all(&bytes);
                    let _ = out.flush();
                }
                ConsoleEvent::Closed => break,
            }
        }
    });

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            line = stdin.next_line() => {
                let Ok(Some(line)) = line else { break };
                match line.trim() {
                    ":quit" => break,
                    ":status" => eprintln!("[kyo-vm] estado: {:?}", vm.status().await),
                    ":net on" => eprintln!("[kyo-vm] red on: {:?}", vm.set_network(true).await),
                    ":net off" => eprintln!("[kyo-vm] red off: {:?}", vm.set_network(false).await),
                    _ => {
                        let mut bytes = line.into_bytes();
                        bytes.push(b'\r');
                        vm.console().write(bytes).await;
                    }
                }
            }
            _ = vm.wait() => {
                eprintln!("\n[kyo-vm] la VM se apagó.");
                return Ok(());
            }
        }
    }

    eprintln!("\n[kyo-vm] apagando...");
    vm.shutdown(Duration::from_secs(20)).await?;
    eprintln!("[kyo-vm] VM apagada.");
    Ok(())
}
