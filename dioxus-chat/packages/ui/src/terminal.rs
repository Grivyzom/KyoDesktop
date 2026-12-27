//! Vista de terminal integrada: pestañas de CMD, PowerShell (normal y administrador), WSL y SSH.
//!
//! El emulador es xterm.js (vendorizado en `assets/vendor/xterm`) dentro del WebView; el PTY vive
//! en Rust (`terminal_backend`). Ambos lados hablan por un único `document::eval` de larga vida.

use crate::terminal_backend::{self as backend, SshHost, TermEvent, TermSpec, TerminalCatalog};
use base64::Engine;
use dioxus::prelude::*;
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};

const XTERM_JS: &str = include_str!("../assets/vendor/xterm/xterm.js");
const XTERM_FIT_JS: &str = include_str!("../assets/vendor/xterm/addon-fit.js");
const XTERM_CSS: &str = include_str!("../assets/vendor/xterm/xterm.css");
const BRIDGE_JS: &str = include_str!("../assets/terminal_bridge.js");

static NEXT_TAB: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq)]
enum TabStatus {
    /// Esperando a xterm.js o al aviso de UAC.
    Starting,
    Running,
    Exited(Option<u32>),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
struct TermTab {
    id: u64,
    title: String,
    spec: TermSpec,
    session: Option<u64>,
    status: TabStatus,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum JsMsg {
    Ready { tab: u64, cols: u16, rows: u16 },
    Restart { tab: u64, cols: u16, rows: u16 },
    Input { tab: u64, data: String },
    Binary { tab: u64, data: String },
    Resize { tab: u64, cols: u16, rows: u16 },
    Copy { tab: u64, text: String },
    Paste { tab: u64 },
}

/// Ejecuta una función bloqueante en un hilo aparte y espera su resultado.
async fn run_blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await.ok()
}

fn session_of(tabs: Signal<Vec<TermTab>>, tab: u64) -> Option<u64> {
    tabs.peek().iter().find(|t| t.id == tab).and_then(|t| t.session)
}

fn update_tab(mut tabs: Signal<Vec<TermTab>>, tab: u64, f: impl FnOnce(&mut TermTab)) {
    if let Some(t) = tabs.write().iter_mut().find(|t| t.id == tab) {
        f(t);
    }
}

/// Abre la sesión real de una pestaña y reenvía su salida a xterm.js hasta que termina.
async fn run_session(tabs: Signal<Vec<TermTab>>, bridge: Signal<Option<document::Eval>>, tab: u64, cols: u16, rows: u16) {
    let Some(spec) = tabs.peek().iter().find(|t| t.id == tab).map(|t| t.spec.clone()) else {
        return;
    };
    let send = move |v: serde_json::Value| {
        if let Some(b) = bridge.peek().as_ref() {
            let _ = b.send(v);
        }
    };
    update_tab(tabs, tab, |t| t.status = TabStatus::Starting);
    if matches!(spec, TermSpec::Shell { elevated: true, .. }) {
        send(serde_json::json!({ "op": "status", "tab": tab, "text": "\x1b[2mEsperando confirmación en el aviso de Control de cuentas de usuario…\x1b[0m\r\n" }));
    }
    let open_spec = spec.clone();
    let result = run_blocking(move || backend::open_session(&open_spec, cols, rows))
        .await
        .unwrap_or_else(|| Err("La apertura de la sesión se interrumpió".into()));

    let (session, mut rx) = match result {
        Ok(ok) => ok,
        Err(msg) => {
            update_tab(tabs, tab, |t| t.status = TabStatus::Failed(msg.clone()));
            send(serde_json::json!({ "op": "error", "tab": tab, "msg": msg }));
            return;
        }
    };
    // La pestaña pudo cerrarse mientras se esperaba la UAC.
    if !tabs.peek().iter().any(|t| t.id == tab) {
        backend::close_session(session);
        return;
    }
    if let TermSpec::Ssh(h) = &spec {
        backend::remember_ssh_host(h);
    }
    update_tab(tabs, tab, |t| {
        t.session = Some(session);
        t.status = TabStatus::Running;
    });

    let b64 = base64::engine::general_purpose::STANDARD;
    let mut exit: Option<Option<u32>> = None;
    while exit.is_none() {
        let Some(ev) = rx.recv().await else { break };
        let mut buf = match ev {
            TermEvent::Output(b) => b,
            TermEvent::Exit(code) => {
                exit = Some(code);
                break;
            }
        };
        // Agrupa lo que ya esté en cola para no saturar el canal con mensajes pequeños.
        while buf.len() < 256 * 1024 {
            match rx.try_recv() {
                Ok(TermEvent::Output(more)) => buf.extend_from_slice(&more),
                Ok(TermEvent::Exit(code)) => {
                    exit = Some(code);
                    break;
                }
                Err(_) => break,
            }
        }
        send(serde_json::json!({ "op": "data", "tab": tab, "b64": b64.encode(&buf) }));
    }
    let code = exit.flatten();
    // Solo si esta pestaña sigue apuntando a esta sesión (no se reinició ni cerró).
    if session_of(tabs, tab) == Some(session) {
        backend::close_session(session);
        update_tab(tabs, tab, |t| {
            t.session = None;
            t.status = TabStatus::Exited(code);
        });
        send(serde_json::json!({ "op": "exit", "tab": tab, "code": code }));
    }
}

/// Muestra un error dentro de la terminal sin dar la sesión por terminada.
fn show_error(bridge: Signal<Option<document::Eval>>, tab: u64, msg: &str) {
    if let Some(b) = bridge.peek().as_ref() {
        let _ = b.send(serde_json::json!({ "op": "status", "tab": tab, "text": format!("\r\n\x1b[31m{msg}\x1b[0m\r\n") }));
    }
}

fn new_tab(mut tabs: Signal<Vec<TermTab>>, mut active: Signal<Option<u64>>, bridge: Signal<Option<document::Eval>>, catalog: &TerminalCatalog, spec: TermSpec) {
    let id = NEXT_TAB.fetch_add(1, Ordering::Relaxed);
    let title = spec.title(catalog);
    // PSReadLine ya implementa Ctrl+Z / Ctrl+Y.
    let native_undo = matches!(&spec, TermSpec::Shell { id, .. } if id != "cmd");
    tabs.write().push(TermTab {
        id,
        title,
        spec,
        session: None,
        status: TabStatus::Starting,
    });
    active.set(Some(id));
    if let Some(b) = bridge.peek().as_ref() {
        let _ = b.send(serde_json::json!({ "op": "create", "tab": id, "native_undo": native_undo }));
    }
}

fn close_tab(mut tabs: Signal<Vec<TermTab>>, mut active: Signal<Option<u64>>, bridge: Signal<Option<document::Eval>>, tab: u64) {
    let removed = {
        let mut list = tabs.write();
        let idx = list.iter().position(|t| t.id == tab);
        idx.map(|i| (i, list.remove(i)))
    };
    let Some((idx, removed)) = removed else { return };
    if let Some(s) = removed.session {
        backend::close_session(s);
    }
    if let Some(b) = bridge.peek().as_ref() {
        let _ = b.send(serde_json::json!({ "op": "dispose", "tab": tab }));
    }
    if *active.peek() == Some(tab) {
        let list = tabs.peek();
        let next = list.get(idx).or_else(|| list.last()).map(|t| t.id);
        drop(list);
        active.set(next);
        if let (Some(n), Some(b)) = (next, bridge.peek().as_ref()) {
            let _ = b.send(serde_json::json!({ "op": "focus", "tab": n }));
        }
    }
}

const ICON_TERMINAL: &str = "M4 17l6-6-6-6M12 19h8";
const ICON_SHIELD: &str = "M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z";
const ICON_EXTERNAL: &str = "M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6M15 3h6v6M10 14L21 3";
const ICON_PLUS: &str = "M12 5v14M5 12h14";
const ICON_REFRESH: &str = "M21 12a9 9 0 1 1-2.64-6.36M21 3v6h-6";
const ICON_LINUX: &str = "M4 6h16v12H4zM8 10l2 2-2 2M12 14h4";
const ICON_SERVER: &str = "M4 4h16v6H4zM4 14h16v6H4zM8 7h.01M8 17h.01";
const ICON_CLOSE: &str = "M6 6l12 12M18 6L6 18";

#[component]
fn TIcon(d: &'static str, class: Option<&'static str>) -> Element {
    rsx! {
        svg {
            class: class.unwrap_or("kyo-term-icon"),
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            path { d: d }
        }
    }
}

/// Vista principal de la terminal integrada.
#[component]
pub fn TerminalView() -> Element {
    let tabs = use_signal(Vec::<TermTab>::new);
    let active = use_signal(|| Option::<u64>::None);
    let mut catalog = use_signal(|| Option::<TerminalCatalog>::None);
    let mut catalog_loading = use_signal(|| false);
    let mut show_launcher = use_signal(|| false);
    let mut notice = use_signal(|| Option::<String>::None);
    let mut bridge = use_signal(|| Option::<document::Eval>::None);

    let mut ssh_host = use_signal(String::new);
    let mut ssh_user = use_signal(String::new);
    let mut ssh_port = use_signal(String::new);

    let mut refresh_catalog = move || {
        if *catalog_loading.peek() {
            return;
        }
        catalog_loading.set(true);
        spawn(async move {
            let c = run_blocking(backend::discover_catalog).await.unwrap_or_default();
            catalog.set(Some(c));
            catalog_loading.set(false);
        });
    };

    // Carga xterm.js + puente una sola vez y escucha los mensajes del WebView.
    use_hook(move || {
        let mut script = String::with_capacity(XTERM_JS.len() + XTERM_FIT_JS.len() + BRIDGE_JS.len() + 128);
        script.push_str("if (!window.Terminal) {\n");
        script.push_str(XTERM_JS);
        script.push_str("\n}\nif (!window.FitAddon) {\n");
        script.push_str(XTERM_FIT_JS);
        script.push_str("\n}\n");
        script.push_str(BRIDGE_JS);
        let eval = document::eval(&script);
        bridge.set(Some(eval.clone()));
        refresh_catalog();

        spawn(async move {
            let mut eval = eval;
            while let Ok(msg) = eval.recv::<JsMsg>().await {
                match msg {
                    JsMsg::Ready { tab, cols, rows } | JsMsg::Restart { tab, cols, rows } => {
                        spawn(run_session(tabs, bridge, tab, cols, rows));
                    }
                    JsMsg::Input { tab, data } => {
                        if let Some(s) = session_of(tabs, tab) {
                            backend::write_input(s, data.as_bytes());
                        }
                    }
                    JsMsg::Binary { tab, data } => {
                        if let Some(s) = session_of(tabs, tab) {
                            let bytes: Vec<u8> = data.chars().map(|c| c as u32 as u8).collect();
                            backend::write_input(s, &bytes);
                        }
                    }
                    JsMsg::Resize { tab, cols, rows } => {
                        if let Some(s) = session_of(tabs, tab) {
                            backend::resize(s, cols, rows);
                        }
                    }
                    JsMsg::Copy { tab, text } => {
                        spawn(async move {
                            let res = run_blocking(move || backend::write_clipboard(text)).await;
                            if let Some(Err(e)) = res {
                                show_error(bridge, tab, &e);
                            }
                        });
                    }
                    JsMsg::Paste { tab } => {
                        spawn(async move {
                            match run_blocking(backend::read_clipboard).await {
                                Some(Ok(text)) if !text.is_empty() => {
                                    if let Some(b) = bridge.peek().as_ref() {
                                        let _ = b.send(serde_json::json!({ "op": "paste", "tab": tab, "text": text }));
                                    }
                                }
                                Some(Err(e)) => show_error(bridge, tab, &e),
                                _ => {}
                            }
                        });
                    }
                }
            }
        });
    });

    let cat = catalog.read().clone();
    let tab_list = tabs.read().clone();
    let active_id = *active.read();
    let launcher_open = *show_launcher.read() || tab_list.is_empty();
    let refresh_icon_class: &'static str = if *catalog_loading.read() { "kyo-term-icon kyo-term-spin" } else { "kyo-term-icon" };

    let mut open = move |spec: TermSpec| {
        let c = catalog.peek().clone().unwrap_or_default();
        new_tab(tabs, active, bridge, &c, spec);
        show_launcher.set(false);
        notice.set(None);
    };

    rsx! {
        document::Style { {XTERM_CSS} }
        div {
            class: "kyo-term-root",

            // ---- Barra superior: pestañas + acciones ------------------------------------
            header {
                class: "kyo-term-header",
                div {
                    class: "kyo-term-title",
                    TIcon { d: ICON_TERMINAL, class: "kyo-term-title-icon" }
                    span { "Terminal" }
                }
                if !tab_list.is_empty() {
                    div {
                        class: "sb-segmented kyo-term-tabs",
                        role: "tablist",
                        aria_label: "Pestañas de terminal",
                        for t in tab_list.iter().cloned() {
                            {
                                let selected = active_id == Some(t.id) && !*show_launcher.read();
                                let tid = t.id;
                                let dot = match &t.status {
                                    TabStatus::Starting => "kyo-term-dot is-starting",
                                    TabStatus::Running => "kyo-term-dot is-running",
                                    TabStatus::Exited(_) => "kyo-term-dot is-exited",
                                    TabStatus::Failed(_) => "kyo-term-dot is-failed",
                                };
                                let elevated = matches!(t.spec, TermSpec::Shell { elevated: true, .. });
                                rsx! {
                                    div {
                                        key: "{tid}",
                                        class: if selected { "sb-segment kyo-term-tab is-selected" } else { "sb-segment kyo-term-tab" },
                                        role: "tab",
                                        aria_selected: if selected { "true" } else { "false" },
                                        title: "{t.title}",
                                        onclick: move |_| {
                                            let mut active = active;
                                            active.set(Some(tid));
                                            show_launcher.set(false);
                                            if let Some(b) = bridge.peek().as_ref() {
                                                let _ = b.send(serde_json::json!({ "op": "focus", "tab": tid }));
                                            }
                                        },
                                        span { class: "{dot}" }
                                        if elevated {
                                            TIcon { d: ICON_SHIELD, class: "kyo-term-tab-shield" }
                                        }
                                        span { class: "kyo-term-tab-label", "{t.title}" }
                                        button {
                                            class: "kyo-term-tab-close",
                                            title: "Cerrar pestaña",
                                            aria_label: "Cerrar pestaña",
                                            onclick: move |e| {
                                                e.stop_propagation();
                                                close_tab(tabs, active, bridge, tid);
                                            },
                                            TIcon { d: ICON_CLOSE, class: "kyo-term-tab-close-icon" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                div { class: "kyo-term-spacer" }
                div {
                    class: "sb-connected",
                    button {
                        class: if launcher_open { "sb-connected-item sb-connected-icon is-active" } else { "sb-connected-item sb-connected-icon" },
                        title: "Nueva pestaña",
                        aria_label: "Nueva pestaña",
                        onclick: move |_| {
                            let next = !*show_launcher.peek();
                            show_launcher.set(next);
                            if !next {
                                if let (Some(t), Some(b)) = (*active.peek(), bridge.peek().as_ref()) {
                                    let _ = b.send(serde_json::json!({ "op": "focus", "tab": t }));
                                }
                            }
                        },
                        TIcon { d: ICON_PLUS }
                    }
                    button {
                        class: "sb-connected-item sb-connected-icon",
                        title: "Volver a detectar shells, distros de WSL y hosts SSH",
                        aria_label: "Actualizar",
                        disabled: *catalog_loading.read(),
                        onclick: move |_| refresh_catalog(),
                        TIcon { d: ICON_REFRESH, class: refresh_icon_class }
                    }
                }
            }

            div {
                class: "kyo-term-body",

                // ---- Paneles de xterm.js (uno por pestaña; Dioxus no toca su contenido) ----
                for t in tab_list.iter() {
                    div {
                        key: "pane-{t.id}",
                        id: "kyo-term-{t.id}",
                        class: "kyo-term-pane",
                        style: if active_id == Some(t.id) && !launcher_open { "display:block" } else { "display:none" },
                    }
                }

                // ---- Lanzador -------------------------------------------------------------
                if launcher_open {
                    div {
                        class: "kyo-term-launcher",
                        match cat {
                            None => rsx! {
                                p { class: "kyo-term-muted", "Detectando shells, WSL y SSH…" }
                            },
                            Some(cat) => rsx! {
                                if let Some(n) = notice.read().clone() {
                                    div { class: "kyo-term-notice", "{n}" }
                                }

                                // Locales
                                section {
                                    class: "kyo-term-section",
                                    h3 { class: "kyo-term-section-title", "Local" }
                                    if cat.shells.is_empty() {
                                        p { class: "kyo-term-muted", "No se encontraron shells." }
                                    }
                                    div {
                                        class: "sb-vgroup",
                                        role: "group",
                                        aria_label: "Shells locales",
                                        for sh in cat.shells.iter().cloned() {
                                            {
                                                let id_normal = sh.id.clone();
                                                let id_admin = sh.id.clone();
                                                let id_ext = sh.id.clone();
                                                rsx! {
                                                    div {
                                                        key: "{sh.id}",
                                                        class: "kyo-term-row",
                                                        button {
                                                            class: "sb-vgroup-item",
                                                            title: "{sh.path}",
                                                            onclick: move |_| open(TermSpec::Shell { id: id_normal.clone(), elevated: false }),
                                                            TIcon { d: ICON_TERMINAL, class: "sb-vgroup-icon" }
                                                            span { class: "sb-vgroup-label", "{sh.label}" }
                                                        }
                                                        div {
                                                            class: "sb-connected kyo-term-row-actions",
                                                            button {
                                                                class: "sb-connected-item kyo-term-admin-btn",
                                                                title: "Abrir como administrador en una pestaña (pide confirmación de UAC)",
                                                                onclick: move |_| open(TermSpec::Shell { id: id_admin.clone(), elevated: true }),
                                                                TIcon { d: ICON_SHIELD }
                                                                span { "Admin" }
                                                            }
                                                            button {
                                                                class: "sb-connected-item sb-connected-icon",
                                                                title: "Abrir como administrador en una ventana externa",
                                                                aria_label: "Administrador en ventana externa",
                                                                onclick: move |_| {
                                                                    let id = id_ext.clone();
                                                                    spawn(async move {
                                                                        let r = run_blocking(move || backend::open_external_elevated(&id)).await;
                                                                        if let Some(Err(e)) = r {
                                                                            notice.set(Some(e));
                                                                        }
                                                                    });
                                                                },
                                                                TIcon { d: ICON_EXTERNAL }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }

                                // WSL
                                section {
                                    class: "kyo-term-section",
                                    h3 { class: "kyo-term-section-title", "WSL" }
                                    if let Some(err) = cat.wsl_error.clone() {
                                        p { class: "kyo-term-muted", "{err}" }
                                    }
                                    if !cat.wsl_distros.is_empty() {
                                        div {
                                            class: "sb-vgroup",
                                            role: "group",
                                            aria_label: "Distribuciones de WSL",
                                            for d in cat.wsl_distros.iter().cloned() {
                                                {
                                                    let distro = d.clone();
                                                    rsx! {
                                                        button {
                                                            key: "{d}",
                                                            class: "sb-vgroup-item",
                                                            onclick: move |_| open(TermSpec::Wsl { distro: distro.clone() }),
                                                            TIcon { d: ICON_LINUX, class: "sb-vgroup-icon" }
                                                            span { class: "sb-vgroup-label", "{d}" }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }

                                // SSH
                                section {
                                    class: "kyo-term-section",
                                    h3 { class: "kyo-term-section-title", "SSH" }
                                    if cat.ssh_path.is_none() {
                                        p { class: "kyo-term-muted", "No se encontró ssh.exe. Instala «Cliente OpenSSH» desde Configuración › Sistema › Características opcionales." }
                                    } else {
                                        if !cat.ssh_config_hosts.is_empty() || !cat.ssh_recent.is_empty() {
                                            div {
                                                class: "sb-vgroup",
                                                role: "group",
                                                aria_label: "Hosts SSH",
                                                for h in cat.ssh_config_hosts.iter().cloned().chain(cat.ssh_recent.iter().cloned()) {
                                                    {
                                                        let label = h.display();
                                                        let from_config = h.alias.is_some();
                                                        let detail = if from_config {
                                                            let mut d = String::new();
                                                            if let Some(u) = &h.user { d.push_str(u); d.push('@'); }
                                                            d.push_str(&h.host);
                                                            if let Some(p) = h.port { d.push_str(&format!(":{p}")); }
                                                            d
                                                        } else {
                                                            "reciente".to_string()
                                                        };
                                                        let h_open = h.clone();
                                                        let h_forget = h.clone();
                                                        rsx! {
                                                            div {
                                                                key: "{label}-{detail}",
                                                                class: "kyo-term-row",
                                                                button {
                                                                    class: "sb-vgroup-item",
                                                                    onclick: move |_| open(TermSpec::Ssh(h_open.clone())),
                                                                    TIcon { d: ICON_SERVER, class: "sb-vgroup-icon" }
                                                                    span { class: "sb-vgroup-label", "{label}" }
                                                                    span { class: "sb-count", "{detail}" }
                                                                }
                                                                if !from_config {
                                                                    button {
                                                                        class: "kyo-term-forget",
                                                                        title: "Olvidar este host",
                                                                        aria_label: "Olvidar host",
                                                                        onclick: move |_| {
                                                                            backend::forget_ssh_host(&h_forget);
                                                                            refresh_catalog();
                                                                        },
                                                                        TIcon { d: ICON_CLOSE }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        form {
                                            class: "kyo-term-ssh-form",
                                            onsubmit: move |e| {
                                                e.prevent_default();
                                                let host = ssh_host.peek().trim().to_string();
                                                let user = ssh_user.peek().trim().to_string();
                                                let port_s = ssh_port.peek().trim().to_string();
                                                let port = if port_s.is_empty() {
                                                    None
                                                } else {
                                                    match port_s.parse::<u16>() {
                                                        Ok(p) => Some(p),
                                                        Err(_) => {
                                                            notice.set(Some("Puerto no válido".into()));
                                                            return;
                                                        }
                                                    }
                                                };
                                                let h = SshHost {
                                                    alias: None,
                                                    host,
                                                    user: (!user.is_empty()).then_some(user),
                                                    port,
                                                };
                                                if let Err(err) = backend::validate_ssh_host(&h) {
                                                    notice.set(Some(err));
                                                    return;
                                                }
                                                open(TermSpec::Ssh(h));
                                            },
                                            input {
                                                class: "kyo-term-input kyo-term-input-host",
                                                placeholder: "host o IP",
                                                value: "{ssh_host}",
                                                spellcheck: "false",
                                                oninput: move |e| ssh_host.set(e.value()),
                                            }
                                            input {
                                                class: "kyo-term-input",
                                                placeholder: "usuario",
                                                value: "{ssh_user}",
                                                spellcheck: "false",
                                                oninput: move |e| ssh_user.set(e.value()),
                                            }
                                            input {
                                                class: "kyo-term-input kyo-term-input-port",
                                                placeholder: "22",
                                                inputmode: "numeric",
                                                value: "{ssh_port}",
                                                oninput: move |e| ssh_port.set(e.value()),
                                            }
                                            button {
                                                class: "kyo-term-primary",
                                                r#type: "submit",
                                                disabled: ssh_host.read().trim().is_empty(),
                                                "Conectar"
                                            }
                                        }
                                        p { class: "kyo-term-hint", "La contraseña o la passphrase se escriben en la propia terminal; Kyo nunca las guarda. Los hosts de ~/.ssh/config aparecen arriba." }
                                    }
                                }
                            },
                        }
                    }
                }
            }
        }
    }
}
