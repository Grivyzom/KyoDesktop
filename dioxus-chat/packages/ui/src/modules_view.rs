//! Vista "Módulos": catálogo instalable de herramientas de desarrollo y apps de trabajo.
//!
//! - Filtro por categoría (segmented control) y por estado, con buscador.
//! - Tarjetas con estado real detectado (versión instalada), origen del paquete y acciones.
//! - Consola en vivo de la instalación en curso; la tarea sigue aunque se cambie de vista.
//! - Alta de módulos personalizados (cualquier paquete de winget / Homebrew).

use dioxus::prelude::*;

use crate::dashboard::{
    Icon, ICON_ALERT, ICON_CHECK, ICON_EXTERNAL, ICON_GRID, ICON_REFRESH, ICON_X,
};
use crate::brand_icons::brand_icon;
use crate::dev_modules::{
    is_safe_command_name, is_safe_package_id, list_versions, slugify, use_dev_modules, DevModule,
    InstallMethod, InstallTarget, ModuleCategory, ModuleJob, ModuleOp, ModuleStatus, ModuleVariant,
    VariantState,
};
use crate::oauth::open_browser_safe;

const CHAT_CSS: &str = include_str!("../assets/styling/chat.css");
const ICON_PLUS: &str = "M12 5v14M5 12h14";
const ICON_SEARCH: &str = "M11 19a8 8 0 1 0 0-16 8 8 0 0 0 0 16zM21 21l-4.35-4.35";
const ICON_DOWNLOAD: &str = "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4M7 10l5 5 5-5M12 15V3";
const ICON_UPGRADE: &str = "M12 19V5M5 12l7-7 7 7";
const ICON_LAYERS: &str = "M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5";
const ICON_TRASH: &str = "M3 6h18M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2";
pub(crate) const ICON_PACKAGE: &str = "M16.5 9.4l-9-5.19M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16zM3.27 6.96L12 12.01l8.73-5.05M12 22.08V12";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StateFilter {
    All,
    Installed,
    Available,
}

#[component]
pub fn ModulesView() -> Element {
    let state = use_dev_modules();
    let mut category = use_signal(|| Option::<ModuleCategory>::None);
    let mut state_filter = use_signal(|| StateFilter::All);
    let mut query = use_signal(String::new);
    let mut show_console = use_signal(|| false);
    let mut show_add = use_signal(|| false);

    // Primera detección al abrir la vista (o si aún no se ha hecho).
    use_hook(move || {
        if state.statuses.peek().is_empty() {
            state.refresh();
        }
    });

    let modules = state.modules.read().clone();
    let statuses = state.statuses.read().clone();
    let variants_map = state.variants.read().clone();
    let detecting = *state.detecting.read();
    let job = state.job.read().clone();
    let last_result = state.last_result.read().clone();
    let pm = state.package_manager.read().clone();
    let installed_total = statuses.values().filter(|s| s.is_installed()).count();

    let q = query.read().trim().to_lowercase();
    let cat = *category.read();
    let sf = *state_filter.read();
    let visible: Vec<DevModule> = modules
        .iter()
        .filter(|m| cat.map(|c| m.category == c).unwrap_or(true))
        .filter(|m| {
            let st = statuses.get(&m.id).cloned().unwrap_or(ModuleStatus::Unknown);
            match sf {
                StateFilter::All => true,
                StateFilter::Installed => st.is_installed(),
                StateFilter::Available => st == ModuleStatus::NotInstalled,
            }
        })
        .filter(|m| {
            q.is_empty()
                || m.name.to_lowercase().contains(&q)
                || m.description.to_lowercase().contains(&q)
                || m.source_label().to_lowercase().contains(&q)
        })
        .cloned()
        .collect();

    let pm_missing = matches!(&pm, Some(None)) && (cfg!(windows) || cfg!(target_os = "macos"));
    let log_lines = state.log.read().clone();
    let console_open = job.is_some() || (*show_console.read() && !log_lines.is_empty());

    rsx! {
        document::Style { href: "chat-css".to_string(), {CHAT_CSS} }

        div {
            class: "dk-root",

            header {
                class: "dk-topbar",
                div {
                    class: "flex items-center gap-3",
                    div { class: "dk-topbar-icon", Icon { d: ICON_PACKAGE } }
                    h1 { class: "dk-topbar-title", "Módulos" }
                    span { class: "dk-chip dk-chip-mono", "{installed_total} instalados" }
                    if let Some(Some(p)) = pm.as_ref() {
                        span {
                            class: "dk-chip dk-chip-mono",
                            title: "Gestor de paquetes del sistema",
                            "{p.name} {p.version.clone().unwrap_or_default()}"
                        }
                    }
                }
                div {
                    class: "flex items-center gap-2",
                    div {
                        class: "sb-segmented",
                        role: "group",
                        aria_label: "Filtrar por estado",
                        for (f, label) in [(StateFilter::All, "Todos"), (StateFilter::Installed, "Instalados"), (StateFilter::Available, "Disponibles")] {
                            button {
                                key: "{label}",
                                class: if sf == f { "sb-segment is-selected" } else { "sb-segment" },
                                aria_pressed: if sf == f { "true" } else { "false" },
                                onclick: move |_| state_filter.set(f),
                                "{label}"
                            }
                        }
                    }
                    button {
                        class: "dk-btn dk-btn-secondary",
                        disabled: detecting,
                        title: "Volver a detectar lo instalado en este equipo",
                        onclick: move |_| state.refresh(),
                        Icon { d: ICON_REFRESH, class: if detecting { "dk-ic animate-spin" } else { "dk-ic" } }
                        if detecting { "Detectando…" } else { "Detectar" }
                    }
                    button {
                        class: "dk-btn dk-btn-primary",
                        onclick: move |_| show_add.set(true),
                        Icon { d: ICON_PLUS }
                        "Módulo personalizado"
                    }
                }
            }

            main {
                class: "dk-scroll",
                div {
                    class: "dashboard-canvas md-canvas",

                    if pm_missing {
                        div {
                            class: "dk-card md-banner",
                            div { class: "dk-card-head-icon dk-tone-warn", Icon { d: ICON_ALERT } }
                            div {
                                class: "flex-1 min-w-0",
                                h3 { class: "font-semibold text-sm",
                                    if cfg!(windows) { "winget no está disponible" } else { "Homebrew no está instalado" }
                                }
                                p { class: "dk-muted",
                                    if cfg!(windows) {
                                        "Kyo usa winget (App Installer de Microsoft) para instalar los módulos del sistema. Instálalo o actualízalo desde Microsoft Store y pulsa Detectar."
                                    } else {
                                        "Kyo usa Homebrew para instalar los módulos del sistema. Instálalo desde brew.sh y pulsa Detectar."
                                    }
                                }
                            }
                            button {
                                class: "dk-btn dk-btn-secondary",
                                onclick: move |_| {
                                    let url = if cfg!(windows) { "https://apps.microsoft.com/detail/9NBLGGH4NNS1" } else { "https://brew.sh/" };
                                    let _ = open_browser_safe(url);
                                },
                                Icon { d: ICON_EXTERNAL }
                                "Obtener"
                            }
                        }
                    }

                    if let Some((ok, msg)) = last_result.as_ref() {
                        div {
                            class: if *ok { "dk-flash animate-fade-in" } else { "dk-card md-error" },
                            Icon { d: if *ok { ICON_CHECK } else { ICON_ALERT } }
                            span { class: "flex-1", "{msg}" }
                            if !log_lines.is_empty() && job.is_none() {
                                button {
                                    class: "dk-link-btn",
                                    onclick: move |_| show_console.set(true),
                                    "Ver registro"
                                }
                            }
                            button {
                                class: "dk-icon-btn",
                                aria_label: "Cerrar aviso",
                                onclick: move |_| { let mut lr = state.last_result; lr.set(None); },
                                Icon { d: ICON_X }
                            }
                        }
                    }

                    // Barra de búsqueda + categorías
                    div {
                        class: "md-toolbar",
                        div {
                            class: "dk-input-wrap md-search",
                            span { class: "dk-input-icon", Icon { d: ICON_SEARCH, class: "dk-ic-sm" } }
                            input {
                                class: "dashboard-input md-search-input",
                                r#type: "search",
                                placeholder: "Buscar Docker, Rust, Figma…",
                                value: "{query}",
                                oninput: move |e| query.set(e.value()),
                            }
                        }
                        div {
                            class: "sb-segmented md-cats",
                            role: "group",
                            aria_label: "Categoría",
                            button {
                                class: if cat.is_none() { "sb-segment is-selected" } else { "sb-segment" },
                                onclick: move |_| category.set(None),
                                "Todas"
                            }
                            for c in ModuleCategory::ALL {
                                button {
                                    key: "{c.short()}",
                                    class: if cat == Some(c) { "sb-segment is-selected" } else { "sb-segment" },
                                    onclick: move |_| category.set(Some(c)),
                                    "{c.short()}"
                                }
                            }
                        }
                    }

                    if visible.is_empty() {
                        div {
                            class: "dk-card text-center py-10 space-y-2",
                            div { class: "dk-hero-icon dk-tone-off mx-auto", Icon { d: ICON_GRID, class: "dk-ic-lg" } }
                            p { class: "dk-muted", "Ningún módulo coincide con el filtro." }
                        }
                    }

                    for c in ModuleCategory::ALL {
                        {
                            let group: Vec<DevModule> = visible.iter().filter(|m| m.category == c).cloned().collect();
                            if group.is_empty() {
                                rsx! {}
                            } else {
                                rsx! {
                                    section {
                                        key: "{c.short()}",
                                        class: "md-section",
                                        div {
                                            class: "md-section-head",
                                            span { class: "dk-eyebrow", "{c.label()}" }
                                            span { class: "sb-count", "{group.len()}" }
                                        }
                                        div {
                                            class: "md-grid",
                                            for m in group {
                                                ModuleCard {
                                                    key: "{m.id}",
                                                    module: m.clone(),
                                                    status: statuses.get(&m.id).cloned().unwrap_or(ModuleStatus::Unknown),
                                                    variants: variants_map.get(&m.id).cloned().unwrap_or_default(),
                                                    requirement_missing: m.requires.as_ref().and_then(|r| {
                                                        let ok = statuses.get(r).map(|s| s.is_installed()).unwrap_or(false);
                                                        if ok { None } else { modules.iter().find(|x| &x.id == r).map(|x| x.name.clone()) }
                                                    }),
                                                    busy: job.clone().filter(|j| j.module_id == m.id),
                                                    other_busy: job.as_ref().map(|j| j.module_id != m.id).unwrap_or(false),
                                                    on_started: move |_| show_console.set(true),
                                                    on_remove_custom: {
                                                        let id = m.id.clone();
                                                        move |_| {
                                                            if let Err(e) = state.remove_custom(&id) {
                                                                let mut lr = state.last_result;
                                                                lr.set(Some((false, e)));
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
                    }

                    p {
                        class: "dk-muted md-footnote",
                        "Los módulos se instalan con el gestor de paquetes de tu sistema. Algunos instaladores piden permisos de administrador (UAC) o reiniciar la sesión para actualizar el PATH."
                    }
                }
            }

            if console_open {
                InstallConsole {
                    on_close: move |_| show_console.set(false),
                }
            }

            if *show_add.read() {
                AddModuleModal { on_close: move |_| show_add.set(false) }
            }
        }
    }
}

/// Logo oficial (Simple Icons) o monograma como respaldo.
#[component]
fn ModuleLogo(module: DevModule) -> Element {
    let icon = module.icon.as_deref().and_then(brand_icon);
    let color = sanitize_color(&module.color);
    // Marcas casi negras o casi blancas (Rust, Vercel, Notion, GitHub, Bun…) usan el color de texto
    // del tema para seguir siendo legibles en claro y oscuro.
    let mono = icon.is_some() && !(0.06..=0.86).contains(&luminance(&color));
    let style = format!("--md-brand: {color};");
    rsx! {
        div {
            class: if mono { "md-logo md-logo-mono" } else { "md-logo" },
            style: "{style}",
            title: "{module.name}",
            if let Some((path, _)) = icon {
                svg {
                    class: "md-logo-svg",
                    view_box: "0 0 24 24",
                    role: "img",
                    path { d: "{path}" }
                }
            } else {
                "{module.monogram()}"
            }
        }
    }
}

/// Luminancia relativa aproximada de un color `#rrggbb`.
fn luminance(hex: &str) -> f32 {
    let h = hex.trim_start_matches('#');
    let full = if h.len() == 3 { h.chars().flat_map(|c| [c, c]).collect::<String>() } else { h.to_string() };
    let ch = |i: usize| u8::from_str_radix(full.get(i..i + 2).unwrap_or("80"), 16).unwrap_or(128) as f32 / 255.0;
    0.2126 * ch(0) + 0.7152 * ch(2) + 0.0722 * ch(4)
}

#[component]
fn ModuleCard(
    module: DevModule,
    status: ModuleStatus,
    variants: Vec<VariantState>,
    requirement_missing: Option<String>,
    busy: Option<ModuleJob>,
    other_busy: bool,
    on_started: EventHandler<()>,
    on_remove_custom: EventHandler<()>,
) -> Element {
    let state = use_dev_modules();
    let mut expanded = use_signal(|| false);
    // Confirmación de desinstalación: `Some("")` = paquete principal, `Some(key)` = variante.
    let mut confirm = use_signal(|| Option::<String>::None);
    let versions = use_signal(|| Option::<Result<Vec<String>, String>>::None);
    let versions_loading = use_signal(|| false);
    let mut picked_version = use_signal(String::new);

    let busy_op = busy.as_ref().map(|j| j.op);
    let (pill_text, pill_class) = match (&status, busy_op) {
        (_, Some(ModuleOp::Install)) => ("Instalando…".to_string(), "dk-status-pill dk-status-info"),
        (_, Some(ModuleOp::Upgrade)) => ("Actualizando…".to_string(), "dk-status-pill dk-status-info"),
        (_, Some(ModuleOp::Uninstall)) => ("Desinstalando…".to_string(), "dk-status-pill dk-status-warn"),
        (ModuleStatus::Installed(Some(v)), _) => (format!("v{}", v.trim_start_matches('v')), "dk-status-pill dk-status-ok"),
        (ModuleStatus::Installed(None), _) => ("Instalado".to_string(), "dk-status-pill dk-status-ok"),
        (ModuleStatus::NotInstalled, _) => ("No instalado".to_string(), "dk-status-pill dk-status-off"),
        (ModuleStatus::Unknown, _) => ("Detectando…".to_string(), "dk-status-pill dk-status-off"),
    };
    let installed = status.is_installed();
    let not_installed = status == ModuleStatus::NotInstalled;
    let auto = module.can_auto_install();
    let has_variants = module.has_variants();
    let can_pick = auto && module.supports_version_pick() && !has_variants;
    let has_panel = auto && (has_variants || can_pick || module.version_note.is_some());
    let installed_variants = variants.iter().filter(|v| v.installed.is_some()).count();
    let latest_label = variants.first().map(|v| v.variant.label.clone());
    let homepage = module.homepage.clone();
    let is_busy = busy.is_some();
    let blocked = is_busy || other_busy;
    let is_open = *expanded.read();

    let start = {
        let module = module.clone();
        move |op: ModuleOp, target: InstallTarget| {
            let mut confirm = confirm;
            confirm.set(None);
            on_started.call(());
            state.run_job(module.clone(), op, target);
        }
    };

    let load_versions = {
        let module = module.clone();
        move || {
            let mut versions_loading = versions_loading;
            if *versions_loading.peek() {
                return;
            }
            versions_loading.set(true);
            let module = module.clone();
            spawn(async move {
                let (mut picked_version, mut versions, mut versions_loading) = (picked_version, versions, versions_loading);
                let res = list_versions(module, None).await;
                if let Ok(list) = &res {
                    if let Some(first) = list.first() {
                        picked_version.set(first.clone());
                    }
                }
                versions.set(Some(res));
                versions_loading.set(false);
            });
        }
    };

    rsx! {
        article {
            class: if installed { "md-card is-installed" } else { "md-card" },
            div {
                class: "md-card-top",
                ModuleLogo { module: module.clone() }
                div {
                    class: "md-card-title",
                    h4 { "{module.name}" }
                    span { class: "md-source dk-mono", title: "{module.source_label()}", "{module.source_label()}" }
                }
                span { class: "{pill_class}",
                    if is_busy { span { class: "md-spinner" } }
                    "{pill_text}"
                }
            }
            p { class: "md-desc", "{module.description}" }

            if installed_variants > 1 {
                p { class: "md-hint md-hint-ok", Icon { d: ICON_LAYERS, class: "dk-ic-xs" } "{installed_variants} versiones instaladas lado a lado" }
            }
            if let Some(req) = requirement_missing.as_ref().filter(|_| !installed) {
                p { class: "md-hint", Icon { d: ICON_ALERT, class: "dk-ic-xs" } "Requiere {req}" }
            }

            div {
                class: "md-actions",
                if confirm.read().as_deref() == Some("") {
                    span { class: "md-confirm-text", "¿Desinstalar {module.name}?" }
                    button {
                        class: "dk-btn dk-btn-xs dk-btn-danger",
                        onclick: {
                            let start = start.clone();
                            move |_| start(ModuleOp::Uninstall, InstallTarget::Latest)
                        },
                        "Sí, desinstalar"
                    }
                    button { class: "dk-btn dk-btn-xs dk-btn-secondary", onclick: move |_| confirm.set(None), "Cancelar" }
                } else {
                    if not_installed && auto {
                        button {
                            class: "dk-btn dk-btn-xs dk-btn-primary",
                            disabled: blocked || requirement_missing.is_some(),
                            title: match &latest_label {
                                Some(l) => format!("Instala la versión más reciente: {l}"),
                                None => "Instala siempre la versión más reciente".to_string(),
                            },
                            onclick: {
                                let start = start.clone();
                                move |_| start(ModuleOp::Install, InstallTarget::Latest)
                            },
                            Icon { d: ICON_DOWNLOAD, class: "dk-ic-sm" }
                            "Instalar última"
                        }
                    }
                    if installed && auto && !has_variants {
                        button {
                            class: "dk-btn dk-btn-xs dk-btn-secondary",
                            disabled: blocked,
                            title: "Actualizar a la versión más reciente",
                            onclick: {
                                let start = start.clone();
                                move |_| start(ModuleOp::Upgrade, InstallTarget::Latest)
                            },
                            Icon { d: ICON_UPGRADE, class: "dk-ic-sm" }
                            "Actualizar"
                        }
                        button {
                            class: "dk-btn dk-btn-xs dk-btn-secondary",
                            disabled: blocked,
                            aria_label: "Desinstalar {module.name}",
                            title: "Desinstalar",
                            onclick: move |_| confirm.set(Some(String::new())),
                            Icon { d: ICON_TRASH, class: "dk-ic-sm" }
                        }
                    }
                    if has_panel {
                        button {
                            class: if is_open { "dk-btn dk-btn-xs dk-btn-secondary is-active" } else { "dk-btn dk-btn-xs dk-btn-secondary" },
                            aria_expanded: if is_open { "true" } else { "false" },
                            onclick: move |_| expanded.set(!is_open),
                            Icon { d: ICON_LAYERS, class: "dk-ic-sm" }
                            if has_variants { "Versiones ({variants.len()})" } else { "Versiones" }
                        }
                    }
                    if !homepage.is_empty() {
                        button {
                            class: if not_installed && !auto { "dk-btn dk-btn-xs dk-btn-primary" } else { "dk-btn dk-btn-xs dk-btn-ghost" },
                            onclick: move |_| { let _ = open_browser_safe(&homepage); },
                            Icon { d: ICON_EXTERNAL, class: "dk-ic-sm" }
                            if not_installed && !auto { "Descargar" } else { "Sitio" }
                        }
                    }
                    if module.custom && !is_busy {
                        button {
                            class: "dk-icon-btn md-remove",
                            title: "Quitar del catálogo (no desinstala)",
                            aria_label: "Quitar módulo personalizado del catálogo",
                            onclick: move |_| on_remove_custom.call(()),
                            Icon { d: ICON_X, class: "dk-ic-sm" }
                        }
                    }
                }
            }

            if is_open {
                div {
                    class: "md-versions",
                    if has_variants {
                        if variants.is_empty() {
                            p { class: "dk-muted", "Buscando versiones disponibles…" }
                        }
                        for (i, vs) in variants.iter().enumerate() {
                            VariantRow {
                                key: "{vs.variant.key}",
                                state: vs.clone(),
                                newest: i == 0,
                                busy: busy.as_ref().map(|j| j.variant_key.as_deref() == Some(vs.variant.key.as_str())).unwrap_or(false),
                                blocked,
                                confirming: confirm.read().as_deref() == Some(vs.variant.key.as_str()),
                                on_install: {
                                    let start = start.clone();
                                    let v = vs.variant.clone();
                                    move |_| start(ModuleOp::Install, InstallTarget::Variant(v.clone()))
                                },
                                on_upgrade: {
                                    let start = start.clone();
                                    let v = vs.variant.clone();
                                    move |_| start(ModuleOp::Upgrade, InstallTarget::Variant(v.clone()))
                                },
                                on_uninstall: {
                                    let start = start.clone();
                                    let v = vs.variant.clone();
                                    move |_| {
                                        if confirm.peek().as_deref() == Some(v.key.as_str()) {
                                            start(ModuleOp::Uninstall, InstallTarget::Variant(v.clone()));
                                        } else {
                                            confirm.set(Some(v.key.clone()));
                                        }
                                    }
                                },
                                on_cancel: move |_| confirm.set(None),
                            }
                        }
                        p {
                            class: "dk-muted md-versions-note",
                            if module.exclusive_variants {
                                "Estas variantes se reemplazan entre sí."
                            } else {
                                "Cada versión se instala aparte y conviven en el equipo."
                            }
                        }
                    }

                    if can_pick {
                        div {
                            class: "md-version-pick",
                            span { class: "md-versions-label", "Versión concreta" }
                            match versions.read().clone() {
                                None => rsx! {
                                    button {
                                        class: "dk-btn dk-btn-xs dk-btn-secondary",
                                        disabled: *versions_loading.read(),
                                        onclick: {
                                            let load_versions = load_versions.clone();
                                            move |_| load_versions()
                                        },
                                        if *versions_loading.read() { span { class: "md-spinner" } "Consultando…" } else { "Ver versiones publicadas" }
                                    }
                                },
                                Some(Err(e)) => rsx! { span { class: "md-hint md-hint-bad", "{e}" } },
                                Some(Ok(list)) if list.is_empty() => rsx! { span { class: "dk-muted", "Sin versiones publicadas." } },
                                Some(Ok(list)) => rsx! {
                                    select {
                                        class: "md-select dk-mono",
                                        aria_label: "Versión a instalar",
                                        value: "{picked_version}",
                                        onchange: move |e| picked_version.set(e.value()),
                                        for (i, v) in list.iter().enumerate() {
                                            option { key: "{v}", value: "{v}", if i == 0 { "{v} (última)" } else { "{v}" } }
                                        }
                                    }
                                    button {
                                        class: "dk-btn dk-btn-xs dk-btn-secondary",
                                        disabled: blocked || picked_version.read().is_empty(),
                                        onclick: {
                                            let start = start.clone();
                                            move |_| {
                                                let v = picked_version.peek().clone();
                                                start(ModuleOp::Install, InstallTarget::Version { variant: None, version: v });
                                            }
                                        },
                                        Icon { d: ICON_DOWNLOAD, class: "dk-ic-sm" }
                                        "Instalar esta"
                                    }
                                },
                            }
                        }
                        p { class: "dk-muted md-versions-note", "Una versión concreta reemplaza a la instalada. \"Instalar última\" y \"Actualizar\" siempre usan la más reciente." }
                    }

                    if let Some(n) = &module.version_note {
                        p { class: "dk-muted md-versions-note", "{n}" }
                    }
                }
            }
        }
    }
}

#[component]
fn VariantRow(
    state: VariantState,
    newest: bool,
    busy: bool,
    blocked: bool,
    confirming: bool,
    on_install: EventHandler<()>,
    on_upgrade: EventHandler<()>,
    on_uninstall: EventHandler<()>,
    on_cancel: EventHandler<()>,
) -> Element {
    let v: &ModuleVariant = &state.variant;
    let installed = state.installed.is_some();
    let installed_ver = state.installed.clone().flatten();
    rsx! {
        div {
            class: if installed { "md-variant is-installed" } else { "md-variant" },
            div {
                class: "md-variant-name",
                span { class: "md-variant-label", "{v.label}" }
                if newest { span { class: "dk-chip dk-chip-accent", "Más reciente" } }
            }
            div {
                class: "md-variant-meta dk-mono",
                if busy {
                    span { class: "md-spinner" }
                } else if let Some(iv) = installed_ver.as_ref() {
                    span { class: "md-variant-ok", "✓ {iv}" }
                } else if installed {
                    span { class: "md-variant-ok", "✓ instalada" }
                } else if let Some(l) = state.latest.as_ref() {
                    span { "{l}" }
                }
            }
            div {
                class: "md-variant-actions",
                if confirming {
                    button { class: "dk-btn dk-btn-xs dk-btn-danger", onclick: move |_| on_uninstall.call(()), "Desinstalar" }
                    button { class: "dk-btn dk-btn-xs dk-btn-secondary", onclick: move |_| on_cancel.call(()), "No" }
                } else if installed {
                    button {
                        class: "dk-btn dk-btn-xs dk-btn-secondary",
                        disabled: blocked,
                        title: "Actualizar {v.label} a su último parche",
                        aria_label: "Actualizar {v.label}",
                        onclick: move |_| on_upgrade.call(()),
                        Icon { d: ICON_UPGRADE, class: "dk-ic-sm" }
                    }
                    button {
                        class: "dk-btn dk-btn-xs dk-btn-secondary",
                        disabled: blocked,
                        title: "Desinstalar {v.label}",
                        aria_label: "Desinstalar {v.label}",
                        onclick: move |_| on_uninstall.call(()),
                        Icon { d: ICON_TRASH, class: "dk-ic-sm" }
                    }
                } else {
                    button {
                        class: if newest { "dk-btn dk-btn-xs dk-btn-primary" } else { "dk-btn dk-btn-xs dk-btn-secondary" },
                        disabled: blocked,
                        onclick: move |_| on_install.call(()),
                        Icon { d: ICON_DOWNLOAD, class: "dk-ic-sm" }
                        "Instalar"
                    }
                }
            }
        }
    }
}

/// Solo colores hex (`#rgb`/`#rrggbb`) para el estilo inline.
fn sanitize_color(c: &str) -> String {
    let ok = c.starts_with('#')
        && (c.len() == 4 || c.len() == 7)
        && c[1..].chars().all(|x| x.is_ascii_hexdigit());
    if ok { c.to_string() } else { "#6366f1".to_string() }
}

#[component]
fn InstallConsole(on_close: EventHandler<()>) -> Element {
    let state = use_dev_modules();
    let job = state.job.read().clone();
    let lines = state.log.read().clone();
    let title = match &job {
        Some(j) => format!(
            "{} {}",
            match j.op {
                ModuleOp::Install => "Instalando",
                ModuleOp::Upgrade => "Actualizando",
                ModuleOp::Uninstall => "Desinstalando",
            },
            j.label
        ),
        None => "Registro de la última operación".to_string(),
    };

    // Mantener el final del registro a la vista.
    use_effect(move || {
        let _n = state.log.read().len();
        spawn(async move {
            let _ = document::eval("const el = document.getElementById('md-console-body'); if (el) el.scrollTop = el.scrollHeight;").await;
        });
    });

    rsx! {
        div {
            class: "md-console",
            role: "log",
            aria_live: "polite",
            div {
                class: "md-console-head",
                if job.is_some() { span { class: "md-spinner" } } else { Icon { d: ICON_CHECK, class: "dk-ic-sm" } }
                span { class: "md-console-title", "{title}" }
                span { class: "sb-count", "{lines.len()}" }
                if job.is_none() {
                    button {
                        class: "dk-icon-btn",
                        aria_label: "Cerrar registro",
                        onclick: move |_| on_close.call(()),
                        Icon { d: ICON_X, class: "dk-ic-sm" }
                    }
                }
            }
            pre {
                id: "md-console-body",
                class: "md-console-body dk-mono",
                for (i, l) in lines.iter().enumerate() {
                    div { key: "{i}", "{l}" }
                }
            }
        }
    }
}

#[component]
fn AddModuleModal(on_close: EventHandler<()>) -> Element {
    let state = use_dev_modules();
    let mut name = use_signal(String::new);
    let mut pkg = use_signal(String::new);
    let mut cask = use_signal(|| false);
    let mut cmd = use_signal(String::new);
    let mut cat = use_signal(|| ModuleCategory::Tooling);
    let mut homepage = use_signal(String::new);
    let mut error = use_signal(|| Option::<String>::None);

    let pkg_label = if cfg!(windows) { "ID de winget" } else { "Fórmula de Homebrew" };
    let pkg_placeholder = if cfg!(windows) { "p. ej. JetBrains.IntelliJIDEA.Community" } else { "p. ej. intellij-idea-ce" };

    let submit = move |_| {
        let n = name.peek().trim().to_string();
        let p = pkg.peek().trim().to_string();
        let c = cmd.peek().trim().to_string();
        let h = homepage.peek().trim().to_string();
        if n.is_empty() || n.len() > 60 {
            error.set(Some("Escribe un nombre (máx. 60 caracteres).".into()));
            return;
        }
        if !is_safe_package_id(&p) {
            error.set(Some(format!("{pkg_label} no válido: usa solo letras, números y . - _ + @ /")));
            return;
        }
        if !c.is_empty() && !is_safe_command_name(&c) {
            error.set(Some("El comando de detección debe ser un ejecutable simple, p. ej. `idea`.".into()));
            return;
        }
        if !h.is_empty() && !h.starts_with("https://") {
            error.set(Some("El sitio web debe empezar por https://".into()));
            return;
        }
        let module = DevModule {
            id: slugify(&n),
            name: n,
            category: *cat.peek(),
            description: "Módulo personalizado.".into(),
            homepage: h,
            method: if cfg!(windows) {
                InstallMethod::System { winget: Some(p), brew: None, brew_cask: false }
            } else {
                InstallMethod::System { winget: None, brew: Some(p), brew_cask: *cask.peek() }
            },
            detect_cmd: if c.is_empty() { None } else { Some(c) },
            detect_args: vec!["--version".into()],
            requires: None,
            mac_app: None,
            icon: None,
            color: "#64748b".into(),
            variants: Vec::new(),
            family: None,
            exclusive_variants: false,
            version_note: None,
            custom: true,
        };
        match state.add_custom(module) {
            Ok(()) => on_close.call(()),
            Err(e) => error.set(Some(e)),
        }
    };

    rsx! {
        div {
            class: "md-modal-backdrop",
            onclick: move |_| on_close.call(()),
            div {
                class: "md-modal",
                role: "dialog",
                aria_modal: "true",
                aria_label: "Añadir módulo personalizado",
                onclick: move |e| e.stop_propagation(),
                div {
                    class: "dk-card-head",
                    div { class: "dk-card-head-icon dk-tone-accent", Icon { d: ICON_PACKAGE } }
                    div {
                        class: "dk-card-head-text",
                        h3 { "Módulo personalizado" }
                        p { class: "dk-muted",
                            if cfg!(windows) { "Cualquier paquete del repositorio de winget (búscalo con `winget search`)." }
                            else { "Cualquier fórmula o cask de Homebrew (búscalo con `brew search`)." }
                        }
                    }
                }
                label { class: "md-field",
                    span { "Nombre" }
                    input { class: "dashboard-input dk-input-plain", value: "{name}", placeholder: "IntelliJ IDEA", oninput: move |e| name.set(e.value()) }
                }
                label { class: "md-field",
                    span { "{pkg_label}" }
                    input { class: "dashboard-input dk-input-plain dk-mono", value: "{pkg}", placeholder: "{pkg_placeholder}", oninput: move |e| pkg.set(e.value()) }
                }
                if cfg!(target_os = "macos") {
                    label { class: "md-check",
                        input { r#type: "checkbox", checked: *cask.read(), onchange: move |e| cask.set(e.checked()) }
                        span { "Es una app (cask)" }
                    }
                }
                label { class: "md-field",
                    span { "Comando para detectar versión (opcional)" }
                    input { class: "dashboard-input dk-input-plain dk-mono", value: "{cmd}", placeholder: "idea", oninput: move |e| cmd.set(e.value()) }
                }
                label { class: "md-field",
                    span { "Sitio web (opcional)" }
                    input { class: "dashboard-input dk-input-plain", value: "{homepage}", placeholder: "https://…", oninput: move |e| homepage.set(e.value()) }
                }
                div { class: "md-field",
                    span { "Categoría" }
                    div {
                        class: "sb-segmented md-cats",
                        for c in ModuleCategory::ALL {
                            button {
                                key: "{c.short()}",
                                r#type: "button",
                                class: if *cat.read() == c { "sb-segment is-selected" } else { "sb-segment" },
                                onclick: move |_| cat.set(c),
                                "{c.short()}"
                            }
                        }
                    }
                }
                if let Some(e) = error.read().as_ref() {
                    p { class: "md-hint md-hint-bad", Icon { d: ICON_ALERT, class: "dk-ic-xs" } "{e}" }
                }
                div {
                    class: "md-modal-actions",
                    button { class: "dk-btn dk-btn-secondary", onclick: move |_| on_close.call(()), "Cancelar" }
                    button { class: "dk-btn dk-btn-primary", onclick: submit, Icon { d: ICON_PLUS } "Añadir al catálogo" }
                }
            }
        }
    }
}
