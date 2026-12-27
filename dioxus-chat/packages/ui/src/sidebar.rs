//! Barra lateral: conversaciones primero, y el resto de vistas a un clic.
//!
//! - «Chats»: todas las conversaciones por fecha, con el proyecto o espacio del que tratan.
//! - «Proyectos»: las mismas, agrupadas por proyecto local y por espacio o bóveda de Kyō Web.
//! - Ancho ajustable arrastrando el borde; por debajo del mínimo se pliega.

use crate::agent_view::{saved_sessions, AgentState};
use crate::chats::{cloud_links, local_projects, period, use_chats, ChatLink, ChatMeta};
use crate::dashboard::{
    use_kyo_cloud, Icon, ICON_ARROW_RIGHT, ICON_CHAT, ICON_CHEVRON, ICON_FOLDER, ICON_GRID, ICON_SERVER,
    ICON_VAULT,
};
use crate::models::{ActiveView, AppTheme, IsSettingsOpen};
use crate::sidecar::SidecarConnectionStatus;
use dioxus::prelude::*;
use kyo_harness::SessionSummary;

const ICON_AGENT: &str = "M7 8h10a3 3 0 0 1 3 3v6a3 3 0 0 1-3 3H7a3 3 0 0 1-3-3v-6a3 3 0 0 1 3-3zM12 8V4M9 13v2M15 13v2";
const ICON_PROMPT: &str = "M4 17l6-6-6-6M12 19h8";
const ICON_TERMINAL: &str = "M5 4h14a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2zM7 9l3 3-3 3M13 15h4";
const ICON_PLUS: &str = "M12 5v14M5 12h14";
const ICON_TOOLS: &str = "M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z";
const ICON_SPACE: &str = "M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8zM14 3v5h5M9 13h6M9 17h4";
const ICON_MORE: &str = "M5 12h.01M12 12h.01M19 12h.01";

/// Proyectos sin conversaciones que se enseñan antes de «Ver más».
const PREVIEW: usize = 6;

const CHAT_CSS: &str = include_str!("../assets/styling/chat.css");

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Chats,
    Projects,
}

/// Conversación del chat o sesión del agente.
#[derive(Clone, PartialEq)]
struct Entry {
    title: String,
    link: ChatLink,
    updated_at: u64,
    source: Source,
}

#[derive(Clone, PartialEq)]
enum Source {
    Chat(u64),
    Agent(SessionSummary),
}

impl Entry {
    fn chat(m: ChatMeta) -> Self {
        Self { title: m.title, link: m.link, updated_at: m.updated_at, source: Source::Chat(m.id) }
    }

    fn agent((s, updated_at): (SessionSummary, u64)) -> Self {
        let title = if s.title.is_empty() { "Sesión del agente".into() } else { s.title.clone() };
        Self { title, link: ChatLink::folder(&s.workspace), updated_at, source: Source::Agent(s) }
    }

    fn key(&self) -> String {
        match &self.source {
            Source::Chat(id) => format!("chat-{id}"),
            Source::Agent(s) => format!("agent-{}", s.path.display()),
        }
    }

    /// `query` ya en minúsculas.
    fn matches(&self, query: &str) -> bool {
        self.title.to_lowercase().contains(query) || self.link.name().to_lowercase().contains(query)
    }
}

#[derive(Clone, PartialEq)]
struct Group {
    link: ChatLink,
    entries: Vec<Entry>,
}

/// Reparte las conversaciones entre los proyectos conocidos. Los que solo se conocen por sus
/// conversaciones también aparecen; las generales no tienen grupo. Con conversaciones, primero.
fn group(known: Vec<ChatLink>, entries: &[Entry]) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    let all = known.into_iter().chain(entries.iter().map(|e| e.link.clone()));
    for link in all.filter(|l| *l != ChatLink::General) {
        if !groups.iter().any(|g| g.link.key() == link.key()) {
            groups.push(Group { link, entries: Vec::new() });
        }
    }
    for entry in entries {
        if let Some(g) = groups.iter_mut().find(|g| g.link.key() == entry.link.key()) {
            g.entries.push(entry.clone());
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.entries.first().map_or(0, |e| e.updated_at)));
    groups
}

/// Cambia de vista, cerrando Configuración si estaba abierta.
fn go(view: ActiveView) {
    if let Some(mut settings) = try_consume_context::<IsSettingsOpen>() {
        settings.0.set(false);
    }
    if let Some(mut active) = try_consume_context::<Signal<ActiveView>>() {
        active.set(view);
    }
}

fn current_view() -> Option<ActiveView> {
    try_consume_context::<Signal<ActiveView>>().map(|v| *v.read())
}

/// Barra lateral de la aplicación.
#[component]
pub fn Sidebar() -> Element {
    // Width state: Base 260px, Min 200px, Max 290px (+30px max)
    let mut width = use_signal(|| 260.0f64);
    let mut is_collapsed = use_signal(|| false);
    let mut is_resizing = use_signal(|| false);
    let search_query = use_signal(String::new);

    let chats = use_chats();
    let is_settings_open = try_use_context::<IsSettingsOpen>();
    let sidecar_state = try_use_context::<Signal<crate::sidecar::SidecarState>>();

    // Theme state (Dark/Light) — shared via context from App
    let mut app_theme = use_context::<AppTheme>();
    let app_theme_mode = try_use_context::<crate::models::AppThemeMode>();

    // Calculated style values
    let current_width = if *is_collapsed.read() { 0.0 } else { *width.read() };
    let resizing_now = *is_resizing.read();

    rsx! {
        // High-performance bundled local stylesheet
        document::Style {
            href: "chat-css".to_string(),
            {CHAT_CSS}
        }

        // Global mouse capture overlay active only while dragging
        if resizing_now {
            div {
                class: "fixed inset-0 z-50 cursor-col-resize select-none bg-transparent",
                onmousemove: move |evt| {
                    let mouse_x = evt.client_coordinates().x;
                    // Clamp between 200px and 290px (+30px over 260px base)
                    if mouse_x < 180.0 {
                        // Dragged past collapse threshold -> collapse
                        is_collapsed.set(true);
                        width.set(260.0);
                        is_resizing.set(false);
                    } else {
                        is_collapsed.set(false);
                        let clamped = mouse_x.clamp(200.0, 290.0);
                        width.set(clamped);
                    }
                },
                onmouseup: move |_| {
                    is_resizing.set(false);
                },
            }
        }

        // Collapsed trigger button (appears when sidebar is collapsed)
        if *is_collapsed.read() {
            button {
                class: "sidebar-floating-expand-btn",
                title: "Expand Sidebar",
                onclick: move |_| {
                    is_collapsed.set(false);
                },
                svg {
                    class: "w-4 h-4",
                    view_box: "0 0 24 24",
                    fill: "none",
                    stroke: "currentColor",
                    stroke_width: "2",
                    stroke_linecap: "round",
                    stroke_linejoin: "round",
                    rect { x: "3", y: "3", width: "18", height: "18", rx: "2" }
                    path { d: "M9 3v18" }
                    path { d: "M14 9l3 3-3 3" }
                }
            }
        }

        // The Sidebar Container
        aside {
            class: if resizing_now {
                "relative flex-none h-full sidebar-container flex flex-col select-none overflow-hidden"
            } else {
                "relative flex-none h-full sidebar-container flex flex-col select-none overflow-hidden sidebar-transition"
            },
            style: "width: {current_width}px;",

            // Content container (invisible if width is 0)
            div {
                class: "flex flex-col h-full w-full min-w-[200px] overflow-hidden",

                // ------------------------------------------------------------
                // 1. TOP DOCK: Primary Actions & Agent Selector
                // ------------------------------------------------------------
                div {
                    class: "sidebar-top-section flex-none",

                    // Header row with collapse button
                    div {
                        class: "sidebar-header-row",
                        div {
                            class: "sidebar-header-badge flex items-center gap-2",
                            // Isotipo Kyo
                            svg {
                                class: "w-4 h-4 text-indigo-400 flex-none",
                                view_box: "0 0 24 24",
                                fill: "none",
                                stroke: "currentColor",
                                stroke_width: "2.2",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                                path { d: "M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5" }
                            }
                            span {
                                class: "font-semibold text-xs tracking-tight",
                                style: "color: var(--kyo-fg-primary);",
                                "Kyo Workspace"
                            }
                            // Solo se menciona el servicio local cuando algo va mal
                            if let Some(sc) = sidecar_state {
                                match sc.read().status {
                                    SidecarConnectionStatus::ConnectedLocal | SidecarConnectionStatus::Detecting => rsx! {},
                                    SidecarConnectionStatus::FallbackCloud => rsx! {
                                        span { class: "dk-dot dk-dot-warn", role: "img", aria_label: "Sin servicio local; se usa la nube", title: "Sin servicio local; se usa la nube" }
                                    },
                                    SidecarConnectionStatus::Disconnected => rsx! {
                                        span { class: "dk-dot dk-dot-danger", role: "img", aria_label: "Servicio local desconectado", title: "Servicio local desconectado" }
                                    },
                                }
                            }
                        }
                        button {
                            class: "sidebar-icon-btn",
                            title: "Colapsar barra lateral",
                            onclick: move |_| {
                                is_collapsed.set(true);
                            },
                            svg {
                                class: "w-3.5 h-3.5",
                                view_box: "0 0 24 24",
                                fill: "none",
                                stroke: "currentColor",
                                stroke_width: "2",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                                rect { x: "3", y: "3", width: "18", height: "18", rx: "2" }
                                path { d: "M9 3v18" }
                                path { d: "M16 15l-3-3 3-3" }
                            }
                        }
                    }
                    button {
                        class: "sb-new-chat group",
                        title: "Nueva conversación general. Para una sobre un proyecto, usa la pestaña Proyectos",
                        onclick: move |_| {
                            chats.start(ChatLink::General);
                            go(ActiveView::Chat);
                        },
                        span { class: "sb-new-chat-icon",
                            Icon { d: ICON_PLUS, class: "w-3 h-3" }
                        }
                        span { class: "sb-new-chat-label", "Nueva conversación" }
                    }

                    Navigation {}
                }

                Conversations { search_query }

                // ------------------------------------------------------------
                // 2b. MUSIC WIDGET: Now Playing / Spotify & SMTC Controls
                // ------------------------------------------------------------
                crate::music::SidebarMusicWidget {}

                // ------------------------------------------------------------
                // 3. BOTTOM DOCK: Settings, Theme, Docs, GitHub
                // ------------------------------------------------------------
                div {
                    class: "sidebar-dock",

                    // CONNECTED BUTTON GROUP: Ajustes · Docs · GitHub
                    div {
                        class: "sb-connected",
                        role: "group",
                        aria_label: "Ajustes y recursos",

                        button {
                            class: "sb-connected-item sb-connected-icon",
                            title: "Ajustes de Kyo y Conexión",
                            onclick: move |_| {
                                if let Some(mut s) = is_settings_open {
                                    s.0.set(true);
                                }
                            },
                            svg {
                                class: "w-4 h-4",
                                view_box: "0 0 24 24",
                                fill: "none",
                                stroke: "currentColor",
                                stroke_width: "2",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                                circle { cx: "12", cy: "12", r: "3" }
                                path { d: "M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1 0 2.83 2 2 0 0 1-2.83 0l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-2 2 2 2 0 0 1-2-2v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83 0 2 2 0 0 1 0-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1-2-2 2 2 0 0 1 2-2h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 0-2.83 2 2 0 0 1 2.83 0l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 2-2 2 2 0 0 1 2 2v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 0 2 2 0 0 1 0 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 2 2 2 2 0 0 1-2 2h-.09a1.65 1.65 0 0 0-1.51 1z" }
                            }
                        }

                        a {
                            class: "sb-connected-item sb-connected-icon",
                            title: "Documentación de Kyo",
                            href: "https://github.com/Grivyzom/KyoDesktop#readme",
                            target: "_blank",
                            rel: "noopener noreferrer",
                            svg {
                                class: "w-4 h-4",
                                view_box: "0 0 24 24",
                                fill: "none",
                                stroke: "currentColor",
                                stroke_width: "2",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                                path { d: "M2 3h6a4 4 0 0 1 4 4v14a3 3 0 0 0-3-3H2z" }
                                path { d: "M22 3h-6a4 4 0 0 0-4 4v14a3 3 0 0 1 3-3h7z" }
                            }
                        }

                        a {
                            class: "sb-connected-item sb-connected-icon",
                            title: "Repositorio en GitHub",
                            href: "https://github.com/Grivyzom/KyoDesktop",
                            target: "_blank",
                            rel: "noopener noreferrer",
                            svg {
                                class: "w-4 h-4",
                                view_box: "0 0 24 24",
                                fill: "currentColor",
                                path {
                                    fill_rule: "evenodd",
                                    clip_rule: "evenodd",
                                    d: "M12 2C6.477 2 2 6.484 2 12.017c0 4.425 2.865 8.18 6.839 9.504.5.092.682-.217.682-.483 0-.237-.008-.868-.013-1.703-2.782.605-3.369-1.343-3.369-1.343-.454-1.158-1.11-1.466-1.11-1.466-.908-.62.069-.608.069-.608 1.003.07 1.53 1.032 1.53 1.032.892 1.53 2.341 1.088 2.91.832.092-.647.35-1.088.636-1.338-2.22-.253-4.555-1.113-4.555-4.951 0-1.093.39-1.988 1.029-2.688-.103-.253-.446-1.272.098-2.65 0 0 .84-.27 2.75 1.026A9.564 9.564 0 0112 6.844c.85.004 1.705.115 2.504.337 1.909-1.296 2.747-1.027 2.747-1.027.546 1.379.202 2.398.1 2.651.64.7 1.028 1.595 1.028 2.688 0 3.848-2.339 4.695-4.566 4.943.359.309.678.92.678 1.855 0 1.338-.012 2.419-.012 2.747 0 .268.18.58.688.482A10.019 10.019 0 0022 12.017C22 6.484 17.522 2 12 2z"
                                }
                            }
                        }
                    }

                    // SEGMENTED CONTROL: Tema (Sistema / Claro / Oscuro)
                    {
                        let mode_now = app_theme_mode
                            .map(|m| *m.0.read())
                            .unwrap_or(if *app_theme.0.read() {
                                crate::models::ThemePreference::Dark
                            } else {
                                crate::models::ThemePreference::Light
                            });
                        rsx! {
                            div {
                                class: "sb-segmented",
                                role: "radiogroup",
                                aria_label: "Tema",
                                for (pref, label) in [
                                    (crate::models::ThemePreference::System, "Tema del sistema"),
                                    (crate::models::ThemePreference::Light, "Modo claro"),
                                    (crate::models::ThemePreference::Dark, "Modo oscuro"),
                                ] {
                                    button {
                                        key: "{label}",
                                        class: if mode_now == pref { "sb-segment sb-segment-icon is-selected" } else { "sb-segment sb-segment-icon" },
                                        role: "radio",
                                        aria_checked: if mode_now == pref { "true" } else { "false" },
                                        title: "{label}",
                                        onclick: move |_| {
                                            let is_dark = match pref {
                                                crate::models::ThemePreference::System => crate::settings::detect_windows_theme_is_dark(),
                                                crate::models::ThemePreference::Dark => true,
                                                crate::models::ThemePreference::Light => false,
                                            };
                                            app_theme.0.set(is_dark);
                                            if let Some(mut m) = app_theme_mode {
                                                m.0.set(pref);
                                            }
                                            let _ = crate::settings::save_theme_mode(pref);
                                        },
                                        match pref {
                                            crate::models::ThemePreference::System => rsx! {
                                                svg {
                                                    class: "w-3.5 h-3.5",
                                                    view_box: "0 0 24 24",
                                                    fill: "none",
                                                    stroke: "currentColor",
                                                    stroke_width: "2",
                                                    stroke_linecap: "round",
                                                    stroke_linejoin: "round",
                                                    rect { x: "2", y: "3", width: "20", height: "14", rx: "2" }
                                                    line { x1: "8", y1: "21", x2: "16", y2: "21" }
                                                    line { x1: "12", y1: "17", x2: "12", y2: "21" }
                                                }
                                            },
                                            crate::models::ThemePreference::Light => rsx! {
                                                svg {
                                                    class: "w-3.5 h-3.5",
                                                    view_box: "0 0 24 24",
                                                    fill: "none",
                                                    stroke: "currentColor",
                                                    stroke_width: "2",
                                                    stroke_linecap: "round",
                                                    stroke_linejoin: "round",
                                                    circle { cx: "12", cy: "12", r: "4" }
                                                    path { d: "M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" }
                                                }
                                            },
                                            crate::models::ThemePreference::Dark => rsx! {
                                                svg {
                                                    class: "w-3.5 h-3.5",
                                                    view_box: "0 0 24 24",
                                                    fill: "none",
                                                    stroke: "currentColor",
                                                    stroke_width: "2",
                                                    stroke_linecap: "round",
                                                    stroke_linejoin: "round",
                                                    path { d: "M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z" }
                                                }
                                            },
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // ----------------------------------------------------------------
            // 4. DRAG RESIZE HANDLE: Right edge controller (+30px max, collapse)
            // ----------------------------------------------------------------
            if !*is_collapsed.read() {
                div {
                    class: "sidebar-drag-handle",
                    onmousedown: move |evt| {
                        evt.stop_propagation();
                        is_resizing.set(true);
                    },
                }
            }
        }
    }
}

/// Vistas de la aplicación. Las menos usadas quedan plegadas.
#[component]
fn Navigation() -> Element {
    let mut more = use_signal(|| false);
    let agent = try_use_context::<AgentState>();
    let modules = try_use_context::<crate::dev_modules::DevModulesState>();
    let vm = try_use_context::<crate::vm_state::TerminalContext>();
    let installing = modules.is_some_and(|m| m.job.read().is_some());
    let vm_on = vm.is_some_and(|v| v.ubuntu_status.read().is_running());
    let inside = matches!(current_view(), Some(ActiveView::Modules | ActiveView::Terminal | ActiveView::Server));
    let expanded = *more.read() || inside;
    rsx! {
        nav { class: "sb-vgroup", aria_label: "Navegación principal",
            NavItem { view: ActiveView::Dashboard, icon: ICON_GRID, label: "Panel de control", hint: "Conexión con Kyō Web y resumen de tu cuenta" }
            NavItem { view: ActiveView::Agent, icon: ICON_AGENT, label: "Agente", hint: "Agente que lee, edita y ejecuta en una carpeta de tu equipo",
                if agent.is_some_and(|a| a.needs_approval()) {
                    span { class: "sb-count", title: "Espera tu permiso", "!" }
                } else if agent.is_some_and(|a| a.is_running()) {
                    span { class: "md-spinner", title: "Trabajando" }
                }
            }
            div { class: "sb-sep", role: "separator" }
            NavItem { view: ActiveView::Projects, icon: ICON_PROMPT, label: "Proyectos & CLI", hint: "Vincular proyectos, gestionar tokens y herramientas MCP (kyo-cli)" }
            NavItem { view: ActiveView::Vault, icon: ICON_VAULT, label: "Bóveda", hint: "Archivos y carpetas de tus bóvedas locales y en la nube" }
            div { class: "sb-sep", role: "separator" }
            button {
                class: "sb-vgroup-item",
                aria_expanded: if expanded { "true" } else { "false" },
                title: "Módulos, terminal y servidor Ubuntu",
                disabled: inside,
                onclick: move |_| more.toggle(),
                Icon { d: ICON_TOOLS, class: "sb-vgroup-icon" }
                span { class: "sb-vgroup-label", "Herramientas" }
                if !expanded && installing {
                    span { class: "md-spinner", title: "Instalación en curso" }
                } else if !expanded && vm_on {
                    span { class: "sb-count", title: "Servidor Ubuntu encendido", "ON" }
                }
                span { class: "sb-trail", Chevron { open: expanded } }
            }
            if expanded {
                NavItem { view: ActiveView::Modules, icon: crate::modules_view::ICON_PACKAGE, label: "Módulos", hint: "Instalar Docker, Rust, Go, Node, Figma, Notion y otros módulos de desarrollo",
                    if installing {
                        span { class: "md-spinner", title: "Instalación en curso" }
                    }
                }
                NavItem { view: ActiveView::Terminal, icon: ICON_TERMINAL, label: "Terminal", hint: "CMD, PowerShell (también como administrador), WSL y SSH" }
                NavItem { view: ActiveView::Server, icon: ICON_SERVER, label: "Servidor Ubuntu", hint: "Ubuntu Server local (máquina virtual)",
                    if vm_on {
                        span { class: "sb-count", title: "Encendido", "ON" }
                    }
                }
            }
        }
    }
}

/// Indica, siempre a la derecha, que la fila se despliega.
#[component]
fn Chevron(open: bool) -> Element {
    rsx! {
        Icon { d: ICON_CHEVRON, class: if open { "dk-ic-sm sb-chevron is-open" } else { "dk-ic-sm sb-chevron" } }
    }
}

#[component]
fn NavItem(view: ActiveView, icon: &'static str, label: &'static str, hint: &'static str, children: Element) -> Element {
    let active = current_view() == Some(view);
    rsx! {
        button {
            class: if active { "sb-vgroup-item is-active" } else { "sb-vgroup-item" },
            aria_current: if active { "page" } else { "false" },
            title: hint,
            onclick: move |_| go(view),
            Icon { d: icon, class: "sb-vgroup-icon" }
            span { class: "sb-vgroup-label", "{label}" }
            span { class: "sb-trail", {children} }
        }
    }
}

/// Buscador y lista de conversaciones.
#[component]
fn Conversations(mut search_query: Signal<String>) -> Element {
    let chats = use_chats();
    let cloud = use_kyo_cloud();
    let agent = try_use_context::<AgentState>();
    let mut tab = use_signal(|| Tab::Chats);
    // Se releen del disco al cambiar de vista, que es cuando pueden haber cambiado.
    let sessions = use_memo(move || {
        let _ = (current_view(), agent.map(|a| a.is_running()));
        saved_sessions()
    });
    let projects = use_memo(move || {
        let _ = current_view();
        local_projects()
    });

    let query = search_query.read().trim().to_lowercase();
    let mut entries: Vec<Entry> = chats.list().into_iter().map(Entry::chat).collect();
    entries.extend(sessions.read().iter().cloned().map(Entry::agent));
    entries.sort_by_key(|e| std::cmp::Reverse(e.updated_at));
    let nothing_yet = entries.is_empty();
    let now = *tab.read();

    rsx! {
        div { class: "sb-chats-head",
            div { class: "sidebar-search-box",
                div { class: "sidebar-search-icon",
                    Icon { d: "M19 11a8 8 0 1 1-16 0 8 8 0 0 1 16 0zM21 21l-4.35-4.35", class: "w-3.5 h-3.5" }
                }
                input {
                    class: "sidebar-search-input",
                    r#type: "search",
                    aria_label: "Buscar chats y proyectos",
                    placeholder: "Buscar chats y proyectos…",
                    value: "{search_query}",
                    oninput: move |e| search_query.set(e.value()),
                }
            }
            div { class: "sb-segmented sb-segmented-block", role: "group", aria_label: "Ver conversaciones por",
                for (value, label) in [(Tab::Chats, "Chats"), (Tab::Projects, "Proyectos")] {
                    button {
                        key: "{label}",
                        class: if now == value { "sb-segment is-selected" } else { "sb-segment" },
                        aria_pressed: if now == value { "true" } else { "false" },
                        onclick: move |_| tab.set(value),
                        "{label}"
                    }
                }
            }
        }
        div { class: "sb-chats",
            if now == Tab::Projects {
                {
                    let (local, remote): (Vec<Entry>, Vec<Entry>) =
                        entries.into_iter().filter(|e| e.link != ChatLink::General).partition(|e| e.link.is_local());
                    let (empty, action) = if cloud.account().is_some() {
                        ("Tu cuenta no tiene espacios.", "Ver tu cuenta")
                    } else {
                        ("Sin conexión con Kyō Web.", "Conectar")
                    };
                    rsx! {
                        ProjectSection {
                            title: "En este equipo",
                            groups: group(projects.read().clone(), &local),
                            query: query.clone(),
                            empty: "Sin proyectos locales.",
                            action: "Vincular una carpeta",
                            view: ActiveView::Projects,
                        }
                        ProjectSection {
                            title: "Kyō Web",
                            groups: group(cloud_links(&cloud), &remote),
                            query,
                            empty,
                            action,
                            view: ActiveView::Dashboard,
                        }
                    }
                }
            } else {
                {
                    let shown: Vec<Entry> = entries.into_iter().filter(|e| e.matches(&query)).collect();
                    let mut periods: Vec<(&'static str, Vec<Entry>)> = Vec::new();
                    for e in shown {
                        let label = period(e.updated_at);
                        match periods.last_mut() {
                            Some((l, list)) if *l == label => list.push(e),
                            _ => periods.push((label, vec![e])),
                        }
                    }
                    rsx! {
                        if nothing_yet {
                            p { class: "sb-hint", "Aquí aparecerán tus chats. Empieza uno con «Nueva conversación»." }
                        } else if periods.is_empty() {
                            p { class: "sb-hint", "Ningún chat coincide con la búsqueda." }
                        }
                        for (label, list) in periods {
                            section { key: "{label}",
                                h2 { class: "sidebar-section-title", "{label}" }
                                for entry in list {
                                    EntryRow { key: "{entry.key()}", entry, show_link: true }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn ProjectSection(
    title: &'static str,
    groups: Vec<Group>,
    query: String,
    empty: &'static str,
    action: &'static str,
    view: ActiveView,
) -> Element {
    let mut show_all = use_signal(|| false);
    let none = groups.is_empty();
    let searching = !query.is_empty();
    let found: Vec<Group> = groups
        .into_iter()
        .filter_map(|mut g| {
            if !g.link.name().to_lowercase().contains(&query) {
                g.entries.retain(|e| e.matches(&query));
                if g.entries.is_empty() {
                    return None;
                }
            }
            Some(g)
        })
        .collect();
    let used = found.iter().filter(|g| !g.entries.is_empty()).count();
    let limit = if searching || *show_all.read() { found.len() } else { used + PREVIEW };
    let hidden = found.len().saturating_sub(limit);
    rsx! {
        section {
            h2 { class: "sidebar-section-title",
                "{title}"
            }
            if none {
                p { class: "sb-hint", "{empty} "
                    button { class: "sidebar-inline-link", onclick: move |_| go(view), "{action}" }
                }
            } else if found.is_empty() {
                p { class: "sb-hint", "Sin coincidencias." }
            }
            for g in found.into_iter().take(limit) {
                ProjectRow { key: "{g.link.key()}", group: g, force_open: searching }
            }
            if hidden > 0 {
                button { class: "sidebar-inline-link", onclick: move |_| show_all.set(true), "Ver {hidden} más" }
            }
        }
    }
}

/// Proyecto con sus conversaciones.
#[component]
fn ProjectRow(group: Group, force_open: bool) -> Element {
    let chats = use_chats();
    let cloud = use_kyo_cloud();
    let mut open = use_signal(|| false);
    let Group { link, entries } = group;
    let expanded = *open.read() || (force_open && !entries.is_empty());
    let count = entries.len();
    let icon = match &link {
        ChatLink::Space { .. } => ICON_SPACE,
        ChatLink::Vault { .. } => ICON_VAULT,
        _ => ICON_FOLDER,
    };
    let (start, target) = (link.clone(), link.clone());
    let hint = match &link {
        ChatLink::Project { root, .. } => root.clone(),
        l => l.name().to_string(),
    };
    rsx! {
        div { class: "sb-project",
            div { class: "sb-row",
                button {
                    class: "sb-row-main",
                    title: "{hint}",
                    aria_expanded: if expanded { "true" } else { "false" },
                    onclick: move |_| open.toggle(),
                    Icon { d: icon, class: "sb-vgroup-icon" }
                    span { class: "sb-row-title", "{link.name()}" }
                    if count > 0 {
                        span { class: "sb-count", title: "Conversaciones", "{count}" }
                    }
                }
                button {
                    class: "sb-row-btn",
                    title: "Nuevo chat sobre {link.name()}",
                    aria_label: "Nuevo chat sobre {link.name()}",
                    onclick: move |_| {
                        chats.start(start.clone());
                        go(ActiveView::Chat);
                    },
                    Icon { d: ICON_PLUS, class: "dk-ic-sm" }
                }
                // El teclado y los lectores de pantalla ya despliegan con el nombre.
                button {
                    class: "sb-row-btn",
                    tabindex: "-1",
                    aria_hidden: "true",
                    onclick: move |_| open.toggle(),
                    Chevron { open: expanded }
                }
            }
            if expanded {
                div { class: "sb-children",
                    for entry in entries {
                        EntryRow { key: "{entry.key()}", entry, show_link: false }
                    }
                    if count == 0 {
                        p { class: "sb-hint", "Aún no hay chats. Crea uno con +." }
                    }
                    button {
                        class: "sidebar-inline-link",
                        onclick: move |_| open_link(&target, cloud),
                        match &link {
                            ChatLink::Space { .. } => "Abrir espacio",
                            ChatLink::Vault { .. } => "Abrir bóveda",
                            _ => "Gestionar proyecto",
                        }
                        Icon { d: ICON_ARROW_RIGHT, class: "dk-ic-xs" }
                    }
                }
            }
        }
    }
}

fn open_link(link: &ChatLink, mut cloud: crate::dashboard::KyoCloud) {
    use crate::dashboard::{CloudResource, CloudResourceKind};
    match link {
        ChatLink::Space { id, .. } => {
            if cloud.open_space.peek().as_ref() != Some(id) {
                cloud.open_page.set(None);
            }
            cloud.open_space.set(Some(id.clone()));
            go(ActiveView::Space);
        }
        ChatLink::Vault { id, name } => {
            let kind = CloudResourceKind::Vault;
            cloud.active_context.set(Some(CloudResource { id: id.clone(), name: name.clone(), kind }));
            go(ActiveView::Vault);
        }
        _ => go(ActiveView::Projects),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum RowMenu {
    Closed,
    Actions,
    Rename,
    Delete,
}

#[component]
fn EntryRow(entry: Entry, show_link: bool) -> Element {
    let chats = use_chats();
    let agent = try_use_context::<AgentState>();
    let mut menu = use_signal(|| RowMenu::Closed);
    let mut name = use_signal(String::new);
    let Entry { title, link, source, .. } = entry;
    let (active, busy, waiting, blocked) = match &source {
        Source::Chat(id) => {
            let open = chats.find_open(*id);
            (
                current_view() == Some(ActiveView::Chat) && chats.current().id == *id,
                open.is_some_and(|c| *c.is_generating.read()),
                open.is_some_and(|c| c.agent.needs_user()),
                false,
            )
        }
        Source::Agent(s) => {
            let open = agent.is_some_and(|a| a.is_open(s));
            let running = agent.is_some_and(|a| a.is_running());
            (
                current_view() == Some(ActiveView::Agent) && open,
                open && running,
                open && agent.is_some_and(|a| a.needs_approval()),
                running && !open,
            )
        }
    };
    let id = match source {
        Source::Chat(id) => Some(id),
        Source::Agent(_) => None,
    };
    let state = *menu.read();
    let old_title = title.clone();
    let mut rename = move || {
        if let Some(id) = id {
            chats.rename(id, &name.peek());
        }
        menu.set(RowMenu::Closed);
    };
    rsx! {
        div { class: "sb-entry",
            div { class: if active { "sb-row is-active" } else { "sb-row" },
                button {
                    class: "sb-row-main",
                    title: if blocked { "El agente está trabajando en otra sesión" } else { "{title}" },
                    aria_current: if active { "true" } else { "false" },
                    disabled: blocked,
                    onclick: move |_| match &source {
                        Source::Chat(id) => {
                            chats.select(*id);
                            go(ActiveView::Chat);
                        }
                        Source::Agent(s) => {
                            if let Some(a) = agent {
                                a.open_saved(s);
                            }
                            go(ActiveView::Agent);
                        }
                    },
                    Icon { d: if id.is_some() { ICON_CHAT } else { ICON_AGENT }, class: "sb-vgroup-icon" }
                    span { class: "sb-row-text",
                        span { class: "sb-row-title", "{title}" }
                        if show_link && link != ChatLink::General {
                            span { class: "sb-row-link", "{link.name()}" }
                        }
                    }
                    if waiting {
                        span { class: "sb-count", title: "Espera tu respuesta", "!" }
                    } else if busy {
                        span { class: "md-spinner", title: "Respondiendo" }
                    }
                }
                if id.is_some() {
                    button {
                        class: "sb-row-btn",
                        title: "Opciones",
                        aria_label: "Opciones de {title}",
                        aria_expanded: if state == RowMenu::Closed { "false" } else { "true" },
                        onclick: move |_| menu.set(if state == RowMenu::Closed { RowMenu::Actions } else { RowMenu::Closed }),
                        Icon { d: ICON_MORE, class: "dk-ic-sm" }
                    }
                }
            }
            match state {
                RowMenu::Closed => rsx! {},
                RowMenu::Actions => rsx! {
                    div { class: "sb-row-menu",
                        button {
                            class: "dk-btn dk-btn-secondary dk-btn-xs",
                            onclick: move |_| {
                                name.set(old_title.clone());
                                menu.set(RowMenu::Rename);
                            },
                            "Renombrar"
                        }
                        button { class: "dk-btn dk-btn-danger dk-btn-xs", onclick: move |_| menu.set(RowMenu::Delete), "Eliminar" }
                    }
                },
                RowMenu::Rename => rsx! {
                    div { class: "sb-row-menu",
                        input {
                            class: "sidebar-search-input sb-rename",
                            aria_label: "Nuevo nombre",
                            value: "{name}",
                            onmounted: move |e| async move {
                                let _ = e.set_focus(true).await;
                            },
                            oninput: move |e| name.set(e.value()),
                            onkeydown: move |e: KeyboardEvent| match e.key() {
                                Key::Enter => rename(),
                                Key::Escape => menu.set(RowMenu::Closed),
                                _ => {}
                            },
                        }
                        button { class: "dk-btn dk-btn-primary dk-btn-xs", onclick: move |_| rename(), "Guardar" }
                    }
                },
                RowMenu::Delete => rsx! {
                    div { class: "sb-row-menu", role: "alertdialog", aria_label: "Eliminar chat",
                        p { class: "sb-hint", "¿Eliminar este chat? No se puede deshacer." }
                        button {
                            class: "dk-btn dk-btn-danger dk-btn-xs",
                            onclick: move |_| {
                                if let Some(id) = id {
                                    chats.delete(id);
                                }
                            },
                            "Eliminar"
                        }
                        button { class: "dk-btn dk-btn-secondary dk-btn-xs", onclick: move |_| menu.set(RowMenu::Closed), "Cancelar" }
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_put_conversations_under_their_project() {
        let space = |id: &str| ChatLink::Space { id: id.into(), name: format!("Espacio {id}") };
        let entry = |id: u64, link: ChatLink| {
            Entry::chat(ChatMeta { id, title: format!("chat {id}"), link, updated_at: id })
        };
        let entries = [entry(9, ChatLink::General), entry(5, space("b")), entry(3, space("z")), entry(2, space("b"))];
        let groups = group(vec![space("a"), space("b")], &entries);
        let summary: Vec<(String, usize)> = groups.iter().map(|g| (g.link.key(), g.entries.len())).collect();
        assert_eq!(summary, [("space:b".into(), 2), ("space:z".into(), 1), ("space:a".into(), 0)]);
        assert!(entries[1].matches("espacio b") && !entries[1].matches("chat 9"));
    }
}
