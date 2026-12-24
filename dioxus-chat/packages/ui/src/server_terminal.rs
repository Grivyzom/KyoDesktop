//! Componente `Terminal` para Kyo Desktop.
//!
//! Modos disponibles:
//! - **Ubuntu Server**: consola de la VM Linux local y privada (`kyo-vm`). Si el servidor está
//!   apagado al abrir la terminal, avisa explícitamente al usuario y le permite activarlo (o
//!   completar la preparación de QEMU / imagen Ubuntu) o cambiar a modo local.
//! - **Modo local · PowerShell**: sesión interactiva de `powershell.exe` vía ConPTY.
//! - **Modo local · CMD**: sesión interactiva de `cmd.exe` vía ConPTY.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use dioxus::prelude::*;
use kyo_vm::{ConsoleEvent, VmLayout};
use serde::Deserialize;
use serde_json::json;

use crate::dashboard::{
    Icon, ICON_ALERT, ICON_CHECK, ICON_LOCK, ICON_POWER, ICON_REFRESH, ICON_SERVER, ICON_SHIELD,
};
use crate::models::AppTheme;
use crate::terminal_pty::{LocalShellKind, TerminalStreamEvent};
use crate::transfer_progress::TransferProgressBar;
use crate::vm_state::{
    detect_qemu_dir, detect_ubuntu_image, download_ubuntu_image, restart_ubuntu_server,
    save_ubuntu_config, start_ubuntu_server, stop_ubuntu_server, toggle_ubuntu_network,
    TerminalContext, TerminalMode, UbuntuServerStatus,
};

const XTERM_CSS: &str = include_str!("../assets/vendor/xterm/xterm-vm.css");
const XTERM_JS: &str = include_str!("../assets/vendor/xterm/xterm.min.js");
const XTERM_FIT_JS: &str = include_str!("../assets/vendor/xterm/addon-fit.min.js");

const ICON_TERMINAL: &str = "M4 17l6-6-6-6M12 19h8";
const ICON_WIFI: &str = "M5 12.55a11 11 0 0 1 14.08 0M1.42 9a16 16 0 0 1 21.16 0M8.53 16.11a6 6 0 0 1 6.95 0M12 20h.01";
const ICON_WIFI_OFF: &str = "M1 1l22 22M16.72 11.06A10.94 10.94 0 0 1 19 12.55M5 12.55a10.94 10.94 0 0 1 5.17-2.39M10.71 5.05A16 16 0 0 1 22.58 9M1.42 9a15.91 15.91 0 0 1 4.7-2.88M8.53 16.11a6 6 0 0 1 6.95 0M12 20h.01";
const ICON_FOLDER_OPEN: &str = "M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z";
const ICON_DOWNLOAD_ICON: &str = "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4M7 10l5 5 5-5M12 15V3";

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TermJsEvent {
    Ready { cols: u16, rows: u16 },
    Input { b64: String },
    Resize { cols: u16, rows: u16 },
}

#[component]
pub fn ServerTerminal() -> Element {
    let mut ctx = use_context::<TerminalContext>();
    let app_theme = use_context::<AppTheme>();
    let is_dark = *app_theme.0.read();

    let mut local_restart_gen = use_signal(|| 0u64);
    let mut local_exited = use_signal(|| false);
    let mut show_advanced_vm = use_signal(|| false);
    let mut config_refresh = use_signal(|| 0u64);

    // Bandera de cancelación de la sesión de puente activa (nunca se lee dentro de use_effect).
    let bridge_stop = use_hook(|| Arc::new(StdMutex::new(None::<Arc<AtomicBool>>)));
    let bridge_stop_drop = bridge_stop.clone();

    // Limpiar sesión de JS y tareas de puente al salir de la vista Terminal.
    use_drop(move || {
        if let Some(prev) = bridge_stop_drop.lock().unwrap().take() {
            prev.store(true, Ordering::SeqCst);
        }
        let _ = document::eval("if (window.__kyoTermCleanup) { window.__kyoTermCleanup(); }");
    });

    // Sincronizar tema oscuro/claro sin reiniciar la terminal.
    use_effect(move || {
        let dark = *app_theme.0.read();
        let theme_json = xterm_theme_json(dark);
        let js = format!("if (window.__kyoTermSetTheme) window.__kyoTermSetTheme({theme_json});");
        let _ = document::eval(&js);
    });

    // Conectar xterm.js con la consola activa (Ubuntu VM o PTY local PowerShell/CMD).
    use_effect(move || {
        let mode = *ctx.mode.read();
        let ubuntu_status = ctx.ubuntu_status.read().clone();
        let vm_opt = ctx.active_vm.read().clone();
        let _restart_tick = *local_restart_gen.read();

        // Cancelar puente anterior antes de decidir si conectamos uno nuevo.
        if let Some(prev) = bridge_stop.lock().unwrap().take() {
            prev.store(true, Ordering::SeqCst);
        }

        // Si estamos en Ubuntu pero el servidor está apagado o en transición, no montamos xterm.
        if mode == TerminalMode::Ubuntu && !ubuntu_status.is_running() {
            let _ = document::eval("if (window.__kyoTermCleanup) { window.__kyoTermCleanup(); }");
            return;
        }

        let stop = Arc::new(AtomicBool::new(false));
        *bridge_stop.lock().unwrap() = Some(stop.clone());

        let initial_theme = xterm_theme_json(*app_theme.0.peek());
        let mut ctx_for_task = ctx;

        spawn(async move {
            local_exited.set(false);
            let js = build_xterm_mount_script(initial_theme);
            let mut eval = document::eval(&js);

            // Esperar a que xterm.js se monte y nos envíe las dimensiones iniciales.
            let (cols, rows) = loop {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                match eval.recv::<TermJsEvent>().await {
                    Ok(TermJsEvent::Ready { cols, rows }) => break (cols.max(20), rows.max(8)),
                    Ok(_) => continue,
                    Err(_) => return,
                }
            };

            if stop.load(Ordering::SeqCst) {
                return;
            }

            match mode {
                TerminalMode::Ubuntu => {
                    let Some(vm) = vm_opt else { return };
                    let (history, mut rx) = vm.console().subscribe();
                    if !history.is_empty() {
                        let _ = eval.send(json!({ "type": "output", "b64": B64.encode(&history) }));
                    }

                    // Tarea de salida: VM -> xterm.js
                    let stop_out = stop.clone();
                    let eval_out = eval;
                    spawn(async move {
                        while !stop_out.load(Ordering::SeqCst) {
                            match rx.recv().await {
                                Ok(ConsoleEvent::Output(bytes)) => {
                                    if eval_out
                                        .send(json!({ "type": "output", "b64": B64.encode(&*bytes) }))
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Ok(ConsoleEvent::Closed) => {
                                    let msg = "\r\n\x1b[90m[Conexión con Ubuntu Server cerrada]\x1b[0m\r\n";
                                    let _ = eval_out.send(json!({
                                        "type": "output",
                                        "b64": B64.encode(msg.as_bytes())
                                    }));
                                    break;
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    });

                    // Bucle de entrada: xterm.js -> VM
                    let console = vm.console().clone();
                    while !stop.load(Ordering::SeqCst) {
                        match eval.recv::<TermJsEvent>().await {
                            Ok(TermJsEvent::Input { b64 }) => {
                                if let Ok(bytes) = B64.decode(b64.as_bytes()) {
                                    let _ = console.write(bytes).await;
                                }
                            }
                            Ok(TermJsEvent::Resize { .. }) => {
                                // La consola serie usa el tamaño del tty del invitado.
                            }
                            Ok(TermJsEvent::Ready { .. }) => {}
                            Err(_) => break,
                        }
                    }
                }
                TerminalMode::LocalPowerShell | TerminalMode::LocalCmd => {
                    let kind = if mode == TerminalMode::LocalPowerShell {
                        LocalShellKind::PowerShell
                    } else {
                        LocalShellKind::Cmd
                    };
                    let session = match ctx_for_task.ensure_local_session(kind, cols, rows) {
                        Ok(s) => s,
                        Err(err) => {
                            let msg = format!("\r\n\x1b[31mError iniciando {}: {err}\x1b[0m\r\n", kind.label());
                            let _ = eval.send(json!({ "type": "output", "b64": B64.encode(msg.as_bytes()) }));
                            return;
                        }
                    };
                    session.resize(cols, rows);
                    let (history, mut rx) = session.subscribe();
                    if !history.is_empty() {
                        let _ = eval.send(json!({ "type": "output", "b64": B64.encode(&history) }));
                    }
                    if session.is_closed() {
                        local_exited.set(true);
                    }

                    // Tarea de salida: PTY local -> xterm.js
                    let stop_out = stop.clone();
                    let eval_out = eval;
                    spawn(async move {
                        while !stop_out.load(Ordering::SeqCst) {
                            match rx.recv().await {
                                Ok(TerminalStreamEvent::Output(bytes)) => {
                                    if eval_out
                                        .send(json!({ "type": "output", "b64": B64.encode(&*bytes) }))
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Ok(TerminalStreamEvent::Closed) => {
                                    local_exited.set(true);
                                    let msg = "\r\n\x1b[90m[Sesión finalizada. Pulsa \"Reiniciar\" para abrir otra.]\x1b[0m\r\n";
                                    let _ = eval_out.send(json!({
                                        "type": "output",
                                        "b64": B64.encode(msg.as_bytes())
                                    }));
                                    break;
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    });

                    // Bucle de entrada: xterm.js -> PTY local
                    while !stop.load(Ordering::SeqCst) {
                        match eval.recv::<TermJsEvent>().await {
                            Ok(TermJsEvent::Input { b64 }) => {
                                if let Ok(bytes) = B64.decode(b64.as_bytes()) {
                                    let _ = session.write(bytes);
                                }
                            }
                            Ok(TermJsEvent::Resize { cols, rows }) => {
                                session.resize(cols, rows);
                            }
                            Ok(TermJsEvent::Ready { .. }) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
        });
    });

    // Lectura de estado actual para el renderizado.
    let mode = *ctx.mode.read();
    let ubuntu_status = ctx.ubuntu_status.read().clone();
    let ubuntu_net = *ctx.ubuntu_network.read();
    let cfg = ctx.config.read().clone();
    let host_report = ctx.host_report.read().clone();
    let dl_progress = ctx.download_progress.read().clone();
    let _cfg_tick = *config_refresh.read();

    let detected_qemu = detect_qemu_dir(cfg.qemu_dir.as_deref());
    let detected_image = detect_ubuntu_image(cfg.ubuntu_image_path.as_deref());
    let can_activate_ubuntu = detected_qemu.is_some() && detected_image.is_some();

    let show_xterm = match mode {
        TerminalMode::Ubuntu => ubuntu_status.is_running(),
        TerminalMode::LocalPowerShell | TerminalMode::LocalCmd => true,
    };

    let (status_dot, status_text, status_cls) = match &ubuntu_status {
        UbuntuServerStatus::Off => ("bg-zinc-400", "Apagado", "term-pill-off"),
        UbuntuServerStatus::Starting => ("bg-amber-400 animate-pulse", "Iniciando...", "term-pill-warn"),
        UbuntuServerStatus::Running => ("bg-emerald-400", "Activo", "term-pill-ok"),
        UbuntuServerStatus::Stopping => ("bg-amber-400 animate-pulse", "Apagando...", "term-pill-warn"),
        UbuntuServerStatus::Error(_) => ("bg-rose-400", "Error", "term-pill-err"),
    };

    rsx! {
        document::Style { {XTERM_CSS} }
        document::Script { {XTERM_JS} }
        document::Script { {XTERM_FIT_JS} }

        div {
            class: "term-shell",

            // ── Barra superior de modos y acciones ───────────────────────────
            header {
                class: "term-header",
                div {
                    class: "term-header-left",
                    div {
                        class: "term-title-group",
                        div {
                            class: "term-title-icon",
                            Icon { d: ICON_TERMINAL, class: "w-4 h-4" }
                        }
                        div {
                            class: "flex flex-col",
                            h1 { class: "term-title", "Terminal" }
                            span {
                                class: "term-subtitle",
                                match mode {
                                    TerminalMode::Ubuntu => "Linux virtualizado · privado y local",
                                    TerminalMode::LocalPowerShell => "Consola local de Windows · PowerShell",
                                    TerminalMode::LocalCmd => "Consola local de Windows · CMD",
                                }
                            }
                        }
                    }

                    // Selector de modo: Ubuntu Server | Local PowerShell | Local CMD
                    nav {
                        class: "term-mode-tabs",
                        aria_label: "Modo de terminal",
                        button {
                            class: if mode == TerminalMode::Ubuntu { "term-mode-tab is-active" } else { "term-mode-tab" },
                            onclick: move |_| ctx.mode.set(TerminalMode::Ubuntu),
                            span { class: "w-2 h-2 rounded-full {status_dot} flex-none" }
                            span { "Ubuntu Server" }
                        }
                        button {
                            class: if mode == TerminalMode::LocalPowerShell { "term-mode-tab is-active" } else { "term-mode-tab" },
                            onclick: move |_| ctx.mode.set(TerminalMode::LocalPowerShell),
                            span { class: "font-mono text-[10px] opacity-80", "PS>" }
                            span { "PowerShell" }
                        }
                        button {
                            class: if mode == TerminalMode::LocalCmd { "term-mode-tab is-active" } else { "term-mode-tab" },
                            onclick: move |_| ctx.mode.set(TerminalMode::LocalCmd),
                            span { class: "font-mono text-[10px] opacity-80", "C:\\" }
                            span { "CMD" }
                        }
                    }
                }

                // Acciones contextuales según el modo
                div {
                    class: "term-header-actions",
                    if mode == TerminalMode::Ubuntu {
                        span {
                            class: "term-status-pill {status_cls}",
                            span { class: "w-1.5 h-1.5 rounded-full {status_dot}" }
                            "Ubuntu: {status_text}"
                        }
                        if ubuntu_status.is_running() {
                            button {
                                class: if ubuntu_net { "dk-btn dk-btn-xs dk-btn-secondary is-active" } else { "dk-btn dk-btn-xs dk-btn-secondary" },
                                title: if ubuntu_net { "Red activada (clic para desconectar)" } else { "Sin red (clic para activar)" },
                                onclick: move |_| toggle_ubuntu_network(ctx),
                                if ubuntu_net {
                                    Icon { d: ICON_WIFI, class: "dk-ic-xs text-emerald-400" }
                                    span { "Red activa" }
                                } else {
                                    Icon { d: ICON_WIFI_OFF, class: "dk-ic-xs text-zinc-400" }
                                    span { "Sin red" }
                                }
                            }
                            button {
                                class: "dk-btn dk-btn-xs dk-btn-secondary",
                                title: "Limpiar pantalla",
                                onclick: move |_| {
                                    let _ = document::eval("if (window.__kyoTermClear) window.__kyoTermClear();");
                                },
                                "Limpiar"
                            }
                            button {
                                class: "dk-btn dk-btn-xs dk-btn-secondary",
                                title: "Reiniciar servidor Ubuntu",
                                onclick: move |_| restart_ubuntu_server(ctx),
                                Icon { d: ICON_REFRESH, class: "dk-ic-xs" }
                                span { "Reiniciar" }
                            }
                            button {
                                class: "dk-btn dk-btn-xs dk-btn-danger",
                                title: "Apagar servidor Ubuntu",
                                onclick: move |_| stop_ubuntu_server(ctx),
                                Icon { d: ICON_POWER, class: "dk-ic-xs" }
                                span { "Apagar" }
                            }
                        } else if !ubuntu_status.is_busy() {
                            button {
                                class: "dk-btn dk-btn-xs dk-btn-primary",
                                disabled: !can_activate_ubuntu,
                                onclick: move |_| start_ubuntu_server(ctx),
                                Icon { d: ICON_POWER, class: "dk-ic-xs" }
                                span { "Activar servidor" }
                            }
                        }
                    } else {
                        // Aviso discreto si Ubuntu está apagado mientras usa modo local
                        if !ubuntu_status.is_running() {
                            button {
                                class: "term-ubuntu-mini-hint",
                                title: "El servidor Ubuntu está apagado. Haz clic para ir a activarlo.",
                                onclick: move |_| ctx.mode.set(TerminalMode::Ubuntu),
                                span { class: "w-1.5 h-1.5 rounded-full bg-amber-400" }
                                span { "Ubuntu apagado" }
                            }
                        } else {
                            span {
                                class: "term-status-pill term-pill-ok",
                                span { class: "w-1.5 h-1.5 rounded-full bg-emerald-400" }
                                "Ubuntu activo en 2º plano"
                            }
                        }
                        button {
                            class: "dk-btn dk-btn-xs dk-btn-secondary",
                            onclick: move |_| {
                                let _ = document::eval("if (window.__kyoTermClear) window.__kyoTermClear();");
                            },
                            "Limpiar"
                        }
                        button {
                            class: if *local_exited.read() { "dk-btn dk-btn-xs dk-btn-primary" } else { "dk-btn dk-btn-xs dk-btn-secondary" },
                            title: "Abrir una nueva sesión de consola local",
                            onclick: move |_| {
                                let kind = if mode == TerminalMode::LocalPowerShell {
                                    LocalShellKind::PowerShell
                                } else {
                                    LocalShellKind::Cmd
                                };
                                let _ = ctx.restart_local_session(kind, 100, 28);
                                let next = *local_restart_gen.read() + 1;
                                local_restart_gen.set(next);
                            },
                            Icon { d: ICON_REFRESH, class: "dk-ic-xs" }
                            span { "Reiniciar sesión" }
                        }
                    }
                }
            }

            // ── Cuerpo principal ─────────────────────────────────────────────
            div {
                class: "term-body",

                if show_xterm {
                    div {
                        class: if is_dark { "term-canvas-wrap is-dark" } else { "term-canvas-wrap is-light" },
                        div {
                            id: "kyo-xterm-host",
                            class: "term-xterm-host",
                        }
                    }
                } else if ubuntu_status.is_busy() {
                    // Transición Starting / Stopping
                    div {
                        class: "term-center-wrap",
                        div {
                            class: "dk-card term-state-card",
                            div {
                                class: "term-state-hero",
                                div {
                                    class: "term-hero-badge is-busy",
                                    Icon { d: ICON_REFRESH, class: "w-6 h-6 animate-spin" }
                                }
                                div {
                                    class: "flex flex-col gap-1",
                                    h2 {
                                        class: "term-state-title",
                                        if matches!(ubuntu_status, UbuntuServerStatus::Starting) {
                                            "Activando servidor Ubuntu..."
                                        } else {
                                            "Apagando servidor Ubuntu..."
                                        }
                                    }
                                    p {
                                        class: "term-state-desc",
                                        if matches!(ubuntu_status, UbuntuServerStatus::Starting) {
                                            "Preparando entorno aislado y conectando la consola serie local. En unos segundos verás el arranque de Linux."
                                        } else {
                                            "Enviando señal ACPI de apagado ordenado a la máquina virtual."
                                        }
                                    }
                                }
                            }
                            div {
                                class: "term-alt-modes",
                                span { class: "text-xs opacity-70", "Mientras esperas, también puedes abrir una consola local:" }
                                div {
                                    class: "flex items-center gap-2 flex-wrap",
                                    button {
                                        class: "dk-btn dk-btn-xs dk-btn-secondary",
                                        onclick: move |_| ctx.mode.set(TerminalMode::LocalPowerShell),
                                        "PowerShell local"
                                    }
                                    button {
                                        class: "dk-btn dk-btn-xs dk-btn-secondary",
                                        onclick: move |_| ctx.mode.set(TerminalMode::LocalCmd),
                                        "CMD local"
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Aviso obligatorio al abrir Terminal con el servidor de Ubuntu apagado
                    div {
                        class: "term-center-wrap",
                        div {
                            class: "dk-card term-state-card",

                            // Banner de aviso principal
                            div {
                                class: "term-alert-banner",
                                div {
                                    class: "term-alert-icon",
                                    Icon { d: ICON_ALERT, class: "w-5 h-5" }
                                }
                                div {
                                    class: "flex flex-col gap-1 flex-1 min-w-0",
                                    strong {
                                        class: "text-sm font-semibold",
                                        style: "color: var(--kyo-fg-primary);",
                                        "El servidor de Ubuntu está apagado"
                                    }
                                    p {
                                        class: "text-xs leading-relaxed",
                                        style: "color: var(--kyo-fg-tertiary);",
                                        "Para usar la terminal de Linux necesitas activar el servidor local de Ubuntu. También puedes cambiar al modo local para usar PowerShell o CMD directamente en Windows."
                                    }
                                }
                            }

                            if let UbuntuServerStatus::Error(ref err) = ubuntu_status {
                                div {
                                    class: "term-error-box",
                                    Icon { d: ICON_ALERT, class: "dk-ic-sm flex-none" }
                                    span { "{err}" }
                                }
                            }

                            // Checklist de componentes requeridos (QEMU, Imagen Ubuntu, Aceleración)
                            div {
                                class: "term-checklist",

                                // 1. Motor QEMU
                                div {
                                    class: "term-check-row",
                                    div {
                                        class: "flex items-start gap-2.5 min-w-0 flex-1",
                                        span {
                                            class: if detected_qemu.is_some() { "term-check-dot is-ok" } else { "term-check-dot is-missing" },
                                            if detected_qemu.is_some() {
                                                Icon { d: ICON_CHECK, class: "w-3 h-3" }
                                            } else {
                                                Icon { d: ICON_SERVER, class: "w-3 h-3" }
                                            }
                                        }
                                        div {
                                            class: "flex flex-col min-w-0",
                                            span { class: "text-xs font-semibold", style: "color: var(--kyo-fg-primary);", "Motor de virtualización QEMU" }
                                            if let Some(ref qdir) = detected_qemu {
                                                span { class: "text-[11px] font-mono truncate opacity-75", "{qdir.display()}" }
                                            } else {
                                                span {
                                                    class: "text-[11px] opacity-75",
                                                    "No detectado. Selecciona la carpeta de QEMU o instálalo con "
                                                    code { class: "font-mono", "winget install SoftwareFreedomConservancy.QEMU" }
                                                }
                                            }
                                        }
                                    }
                                    button {
                                        class: "dk-btn dk-btn-xs dk-btn-secondary flex-none",
                                        onclick: move |_| {
                                            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                                let mut next_cfg = ctx.config.read().clone();
                                                next_cfg.qemu_dir = Some(folder);
                                                save_ubuntu_config(&next_cfg);
                                                ctx.config.set(next_cfg);
                                                let tick = *config_refresh.read() + 1;
                                                config_refresh.set(tick);
                                            }
                                        },
                                        Icon { d: ICON_FOLDER_OPEN, class: "dk-ic-xs" }
                                        span { "Buscar carpeta..." }
                                    }
                                }

                                // 2. Imagen Ubuntu Server
                                div {
                                    class: "term-check-row",
                                    div {
                                        class: "flex items-start gap-2.5 min-w-0 flex-1",
                                        span {
                                            class: if detected_image.is_some() { "term-check-dot is-ok" } else { "term-check-dot is-missing" },
                                            if detected_image.is_some() {
                                                Icon { d: ICON_CHECK, class: "w-3 h-3" }
                                            } else {
                                                Icon { d: ICON_DOWNLOAD_ICON, class: "w-3 h-3" }
                                            }
                                        }
                                        div {
                                            class: "flex flex-col min-w-0",
                                            span { class: "text-xs font-semibold", style: "color: var(--kyo-fg-primary);", "Imagen Ubuntu Server 24.04 LTS" }
                                            if let Some(ref img) = detected_image {
                                                span { class: "text-[11px] font-mono truncate opacity-75", "{img.display()}" }
                                            } else {
                                                span {
                                                    class: "text-[11px] opacity-75",
                                                    "No instalada en "
                                                    code { class: "font-mono", "{VmLayout::with_default_root().images_dir().display()}" }
                                                }
                                            }
                                        }
                                    }
                                    div {
                                        class: "flex items-center gap-1.5 flex-none",
                                        if detected_image.is_none() {
                                            button {
                                                class: "dk-btn dk-btn-xs dk-btn-primary",
                                                disabled: dl_progress.as_ref().is_some_and(|p| p.is_active()),
                                                onclick: move |_| download_ubuntu_image(ctx),
                                                Icon { d: ICON_DOWNLOAD_ICON, class: "dk-ic-xs" }
                                                span { "Descargar (~600 MB)" }
                                            }
                                        }
                                        button {
                                            class: "dk-btn dk-btn-xs dk-btn-secondary",
                                            onclick: move |_| {
                                                if let Some(file) = rfd::FileDialog::new()
                                                    .add_filter("Imágenes VM", &["img", "qcow2"])
                                                    .pick_file()
                                                {
                                                    let mut next_cfg = ctx.config.read().clone();
                                                    next_cfg.ubuntu_image_path = Some(file);
                                                    save_ubuntu_config(&next_cfg);
                                                    ctx.config.set(next_cfg);
                                                    let tick = *config_refresh.read() + 1;
                                                    config_refresh.set(tick);
                                                }
                                            },
                                            "Seleccionar archivo..."
                                        }
                                    }
                                }

                                // 3. Aceleración del host
                                div {
                                    class: "term-check-row",
                                    div {
                                        class: "flex items-start gap-2.5 min-w-0 flex-1",
                                        span {
                                            class: if host_report.hw_accel_available { "term-check-dot is-ok" } else { "term-check-dot is-warn" },
                                            Icon { d: ICON_SHIELD, class: "w-3 h-3" }
                                        }
                                        div {
                                            class: "flex flex-col min-w-0",
                                            span { class: "text-xs font-semibold", style: "color: var(--kyo-fg-primary);", "Aceleración de virtualización" }
                                            span { class: "text-[11px] opacity-75 leading-snug", "{host_report.detail}" }
                                        }
                                    }
                                }
                            }

                            if let Some(ref prog) = dl_progress {
                                TransferProgressBar { progress: prog.clone(), compact: true }
                            }

                            // Opciones rápidas de la VM (RAM / CPUs / Privacidad de red)
                            div {
                                class: "term-vm-opts",
                                button {
                                    class: "text-[11px] font-medium opacity-75 hover:opacity-100 flex items-center gap-1.5",
                                    onclick: move |_| {
                                        let cur = *show_advanced_vm.read();
                                        show_advanced_vm.set(!cur);
                                    },
                                    Icon { d: ICON_LOCK, class: "dk-ic-xs" }
                                    span {
                                        if *show_advanced_vm.read() {
                                            "Ocultar configuración de recursos"
                                        } else {
                                            "Configuración: {cfg.memory_mb} MB RAM · {cfg.cpus} vCPU · Red al iniciar: "
                                        }
                                    }
                                    if !*show_advanced_vm.read() {
                                        strong { if cfg.network_at_boot { "Activada" } else { "Desactivada (privada)" } }
                                    }
                                }

                                if *show_advanced_vm.read() {
                                    div {
                                        class: "term-vm-opts-grid",
                                        label {
                                            class: "term-opt-field",
                                            span { "Memoria RAM" }
                                            select {
                                                class: "term-select",
                                                value: "{cfg.memory_mb}",
                                                onchange: move |evt| {
                                                    if let Ok(val) = evt.value().parse::<u32>() {
                                                        let mut next = ctx.config.read().clone();
                                                        next.memory_mb = val;
                                                        save_ubuntu_config(&next);
                                                        ctx.config.set(next);
                                                    }
                                                },
                                                option { value: "1024", "1024 MB (1 GB)" }
                                                option { value: "2048", "2048 MB (2 GB)" }
                                                option { value: "4096", "4096 MB (4 GB)" }
                                                option { value: "8192", "8192 MB (8 GB)" }
                                            }
                                        }
                                        label {
                                            class: "term-opt-field",
                                            span { "Núcleos CPU" }
                                            select {
                                                class: "term-select",
                                                value: "{cfg.cpus}",
                                                onchange: move |evt| {
                                                    if let Ok(val) = evt.value().parse::<u32>() {
                                                        let mut next = ctx.config.read().clone();
                                                        next.cpus = val;
                                                        save_ubuntu_config(&next);
                                                        ctx.config.set(next);
                                                    }
                                                },
                                                option { value: "1", "1 vCPU" }
                                                option { value: "2", "2 vCPU" }
                                                option { value: "4", "4 vCPU" }
                                                option { value: "6", "6 vCPU" }
                                            }
                                        }
                                        label {
                                            class: "term-opt-check",
                                            input {
                                                r#type: "checkbox",
                                                checked: cfg.network_at_boot,
                                                onchange: move |evt| {
                                                    let mut next = ctx.config.read().clone();
                                                    next.network_at_boot = evt.checked();
                                                    save_ubuntu_config(&next);
                                                    ctx.config.set(next);
                                                },
                                            }
                                            span { "Permitir red al arrancar (modificable en vivo)" }
                                        }
                                    }
                                }
                            }

                            // Botón principal para activar Ubuntu + accesos directos a modo local
                            div {
                                class: "term-cta-row",
                                button {
                                    class: "dk-btn dk-btn-lg dk-btn-primary",
                                    disabled: !can_activate_ubuntu,
                                    onclick: move |_| start_ubuntu_server(ctx),
                                    Icon { d: ICON_POWER, class: "dk-ic-sm" }
                                    span { "Activar servidor Ubuntu" }
                                }
                                div {
                                    class: "flex items-center gap-2 flex-wrap",
                                    button {
                                        class: "dk-btn dk-btn-secondary",
                                        onclick: move |_| ctx.mode.set(TerminalMode::LocalPowerShell),
                                        span { class: "font-mono text-xs opacity-75", "PS>" }
                                        span { "Modo local: PowerShell" }
                                    }
                                    button {
                                        class: "dk-btn dk-btn-secondary",
                                        onclick: move |_| ctx.mode.set(TerminalMode::LocalCmd),
                                        span { class: "font-mono text-xs opacity-75", "C:\\" }
                                        span { "Modo local: CMD" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn xterm_theme_json(is_dark: bool) -> &'static str {
    if is_dark {
        r##"{
            "background": "#0c0d12",
            "foreground": "#e4e4e7",
            "cursor": "#818cf8",
            "cursorAccent": "#0c0d12",
            "selectionBackground": "rgba(99, 102, 241, 0.35)",
            "black": "#18181b",
            "red": "#f87171",
            "green": "#34d399",
            "yellow": "#fbbf24",
            "blue": "#60a5fa",
            "magenta": "#c084fc",
            "cyan": "#22d3ee",
            "white": "#e4e4e7",
            "brightBlack": "#52525b",
            "brightRed": "#fca5a5",
            "brightGreen": "#6ee7b7",
            "brightYellow": "#fde047",
            "brightBlue": "#93c5fd",
            "brightMagenta": "#d8b4fe",
            "brightCyan": "#67e8f9",
            "brightWhite": "#fafafa"
        }"##
    } else {
        r##"{
            "background": "#f8fafc",
            "foreground": "#0f172a",
            "cursor": "#4f46e5",
            "cursorAccent": "#f8fafc",
            "selectionBackground": "rgba(79, 70, 229, 0.22)",
            "black": "#0f172a",
            "red": "#dc2626",
            "green": "#059669",
            "yellow": "#d97706",
            "blue": "#2563eb",
            "magenta": "#9333ea",
            "cyan": "#0891b2",
            "white": "#e2e8f0",
            "brightBlack": "#475569",
            "brightRed": "#ef4444",
            "brightGreen": "#10b981",
            "brightYellow": "#f59e0b",
            "brightBlue": "#3b82f6",
            "brightMagenta": "#a855f7",
            "brightCyan": "#06b6d4",
            "brightWhite": "#f8fafc"
        }"##
    }
}

fn build_xterm_mount_script(initial_theme_json: &str) -> String {
    format!(
        r##"
        (async () => {{
            if (window.__kyoTermCleanup) {{
                try {{ window.__kyoTermCleanup(); }} catch (_) {{}}
            }}

            for (let i = 0; i < 120; i++) {{
                if (window.Terminal && window.FitAddon && document.getElementById('kyo-xterm-host')) break;
                await new Promise(r => setTimeout(r, 20));
            }}

            const host = document.getElementById('kyo-xterm-host');
            if (!host || !window.Terminal || !window.FitAddon) return;

            let alive = true;
            const term = new window.Terminal({{
                cursorBlink: true,
                fontSize: 13.5,
                lineHeight: 1.25,
                scrollback: 5000,
                fontFamily: "'Cascadia Mono', 'Cascadia Code', 'Consolas', ui-monospace, monospace",
                theme: {initial_theme_json},
                allowProposedApi: true,
            }});

            const fitAddon = new window.FitAddon.FitAddon();
            term.loadAddon(fitAddon);
            term.open(host);

            const sendB64 = (type, str) => {{
                const bytes = new TextEncoder().encode(str);
                let bin = '';
                for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
                dioxus.send({{ type, b64: btoa(bin) }});
            }};

            term.attachCustomKeyEventHandler((ev) => {{
                if (ev.type === 'keydown' && ev.ctrlKey && ev.shiftKey && ev.code === 'KeyC') {{
                    const sel = term.getSelection();
                    if (sel && navigator.clipboard) navigator.clipboard.writeText(sel);
                    return false;
                }}
                if (ev.type === 'keydown' && ev.ctrlKey && ev.shiftKey && ev.code === 'KeyV') {{
                    if (navigator.clipboard) navigator.clipboard.readText().then(t => {{ if (t) term.paste(t); }});
                    return false;
                }}
                if (ev.type === 'keydown' && ev.ctrlKey && !ev.shiftKey && ev.code === 'KeyC' && term.hasSelection()) {{
                    if (navigator.clipboard) navigator.clipboard.writeText(term.getSelection());
                    term.clearSelection();
                    return false;
                }}
                return true;
            }});

            term.onData((data) => {{
                if (alive) sendB64('input', data);
            }});

            const doFit = () => {{
                if (!alive) return;
                try {{
                    fitAddon.fit();
                    dioxus.send({{ type: 'resize', cols: term.cols, rows: term.rows }});
                }} catch (_) {{}}
            }};

            const ro = new ResizeObserver(() => doFit());
            ro.observe(host);

            window.__kyoTermSetTheme = (t) => {{
                try {{ term.options.theme = t; }} catch (_) {{}}
            }};
            window.__kyoTermClear = () => {{
                try {{ term.clear(); term.focus(); }} catch (_) {{}}
            }};
            window.__kyoTermCleanup = () => {{
                alive = false;
                try {{ ro.disconnect(); }} catch (_) {{}}
                try {{ term.dispose(); }} catch (_) {{}}
                window.__kyoTermSetTheme = null;
                window.__kyoTermClear = null;
            }};

            requestAnimationFrame(() => {{
                try {{ fitAddon.fit(); }} catch (_) {{}}
                term.focus();
                dioxus.send({{ type: 'ready', cols: term.cols, rows: term.rows }});
            }});

            while (alive) {{
                let msg;
                try {{
                    msg = await dioxus.recv();
                }} catch (_) {{
                    break;
                }}
                if (!alive || !msg) break;
                if (msg.type === 'output' && msg.b64) {{
                    const bin = atob(msg.b64);
                    const arr = new Uint8Array(bin.length);
                    for (let i = 0; i < bin.length; i++) arr[i] = bin.charCodeAt(i);
                    term.write(arr);
                }}
            }}
        }})();
        "##
    )
}
