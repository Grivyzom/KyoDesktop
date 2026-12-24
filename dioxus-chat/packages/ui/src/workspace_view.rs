//! Vistas de Kyō Web dentro del escritorio:
//! - [`SpaceView`]: espacio con su árbol de páginas (estilo Notion), el contenido renderizado
//!   y edición de páginas (markdown y bloques del editor web) con detección de conflictos.
//! - [`VaultView`]: bóveda con carpetas y archivos, en solo lectura.
//!
//! El espacio abierto se mantiene al día por su WebSocket (`spaces/{id}/ws`): cada cambio
//! remoto de páginas o del árbol recarga el espacio sin parpadeo. Si el canal cae, se vuelve
//! al refresco periódico cada [`LIVE_REFRESH_SECS`] hasta reconectar.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use dioxus::prelude::*;

use crate::dashboard::{
    open_in_browser, use_kyo_cloud, CloudResource, Icon, ICON_ALERT, ICON_CHAT, ICON_CHECK, ICON_CHEVRON,
    ICON_EXTERNAL, ICON_FOLDER, ICON_REFRESH, ICON_VAULT, ICON_X, KYO_WEB_URL,
};
use crate::kyo_api::{
    format_bytes, short_datetime, ApiError, BlockPatch, KyoClient, SpaceDetail, SpacePage, VaultDetail,
};
use crate::markdown::page_content_to_html;
use crate::models::ActiveView;
use crate::page_edit::{
    apply_changes, block_ids, diff_blocks, new_paragraph, now_ms, page_format, parse_blocks, to_edit_blocks,
    EditBlock, PageFormat,
};

const CHAT_CSS: &str = include_str!("../assets/styling/chat.css");

/// Intervalo de refresco de respaldo mientras el WebSocket del espacio no está conectado.
const LIVE_REFRESH_SECS: u64 = 20;

const ICON_PAGE: &str = "M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8zM14 2v6h6M8 13h8M8 17h5";
const ICON_FILE: &str = "M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8zM14 2v6h6";
const ICON_USERS: &str = "M17 21v-2a4 4 0 0 0-4-4H5a4 4 0 0 0-4 4v2M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM23 21v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75";
const ICON_EYE: &str = "M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8zM12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z";
const ICON_EDIT: &str = "M12 20h9M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4z";
const ICON_PLUS: &str = "M12 5v14M5 12h14";

/// Fila del árbol de páginas ya aplanado.
#[derive(Clone, PartialEq)]
struct TreeRow {
    page: SpacePage,
    depth: usize,
    has_children: bool,
}

/// Aplana el árbol de páginas (por `parent_id`, ordenado por `position`) respetando las
/// ramas colapsadas.
fn flatten_tree(pages: &[SpacePage], collapsed: &HashSet<String>) -> Vec<TreeRow> {
    let ids: HashSet<&str> = pages.iter().map(|p| p.id.as_str()).collect();
    let mut children: HashMap<Option<&str>, Vec<&SpacePage>> = HashMap::new();
    for p in pages {
        let parent = p.parent_id.as_deref().filter(|pid| !pid.is_empty() && ids.contains(pid));
        children.entry(parent).or_default().push(p);
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.title.cmp(&b.title)));
    }

    fn walk<'a>(
        parent: Option<&'a str>,
        depth: usize,
        children: &HashMap<Option<&'a str>, Vec<&'a SpacePage>>,
        collapsed: &HashSet<String>,
        out: &mut Vec<TreeRow>,
    ) {
        let Some(list) = children.get(&parent) else { return };
        for p in list {
            let has_children = children.get(&Some(p.id.as_str())).map(|c| !c.is_empty()).unwrap_or(false);
            out.push(TreeRow { page: (*p).clone(), depth, has_children });
            if has_children && !collapsed.contains(&p.id) && depth < 12 {
                walk(Some(p.id.as_str()), depth + 1, children, collapsed, out);
            }
        }
    }

    let mut out = Vec::with_capacity(pages.len());
    walk(None, 0, &children, collapsed, &mut out);
    out
}

/// Cadena de títulos desde la raíz hasta la página (sin incluirla).
fn breadcrumb(pages: &[SpacePage], page: &SpacePage) -> Vec<String> {
    let by_id: HashMap<&str, &SpacePage> = pages.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut trail = Vec::new();
    let mut cur = page.parent_id.as_deref();
    while let Some(pid) = cur {
        let Some(parent) = by_id.get(pid) else { break };
        trail.push(parent.title.clone());
        cur = parent.parent_id.as_deref();
        if trail.len() > 12 {
            break;
        }
    }
    trail.reverse();
    trail
}

fn is_readable(p: &SpacePage) -> bool {
    !p.is_group && p.kind != "group" && p.kind != "section"
}

/// Mismos roles que habilitan la edición en Kyō Web.
fn role_can_edit(role: &str) -> bool {
    matches!(role, "owner" | "admin" | "editor")
}

// ── Edición ─────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum EditBody {
    Markdown(String),
    Blocks { blocks: Vec<EditBlock>, deleted: Vec<String> },
}

#[derive(Clone, Debug, PartialEq)]
enum SaveState {
    Idle,
    Saving,
    Failed(String),
    /// Versión remota con la que chocó el guardado. El texto local sigue en el editor.
    Conflict(Box<SpacePage>),
}

/// Página en edición. `base_*` es la versión sobre la que se empezó a editar: si el servidor
/// ya no la tiene al guardar, hay conflicto.
#[derive(Clone, Debug, PartialEq)]
struct EditSession {
    space_id: String,
    page_id: String,
    base_version: u64,
    base_content: String,
    body: EditBody,
    state: SaveState,
}

impl EditSession {
    fn start(space_id: &str, page: &SpacePage) -> Self {
        let body = match page_format(&page.content) {
            PageFormat::Blocks => EditBody::Blocks {
                blocks: to_edit_blocks(&parse_blocks(&page.content).unwrap_or_default()),
                deleted: Vec::new(),
            },
            PageFormat::Markdown => EditBody::Markdown(page.content.clone()),
        };
        Self {
            space_id: space_id.to_string(),
            page_id: page.id.clone(),
            base_version: page.version,
            base_content: page.content.clone(),
            body,
            state: SaveState::Idle,
        }
    }

    fn is_dirty(&self) -> bool {
        match &self.body {
            EditBody::Markdown(text) => *text != self.base_content,
            EditBody::Blocks { blocks, deleted } => !deleted.is_empty() || blocks.iter().any(|b| b.editable && b.is_dirty()),
        }
    }

    fn is_saving(&self) -> bool {
        self.state == SaveState::Saving
    }

    /// Acepta `remote` como nueva base conservando las ediciones locales ("guardar mi versión").
    fn rebase(&mut self, remote: &SpacePage) {
        self.base_version = remote.version;
        self.base_content = remote.content.clone();
        self.state = SaveState::Idle;
    }

    fn set_block_text(&mut self, id: &str, text: String) {
        if let EditBody::Blocks { blocks, .. } = &mut self.body {
            if let Some(b) = blocks.iter_mut().find(|b| b.id == id) {
                b.text = text;
            }
        }
    }

    fn insert_paragraph_after(&mut self, after: Option<&str>) {
        if let EditBody::Blocks { blocks, .. } = &mut self.body {
            let at = after.and_then(|id| blocks.iter().position(|b| b.id == id)).map(|i| i + 1).unwrap_or(blocks.len());
            blocks.insert(at, new_paragraph());
        }
    }

    fn remove_block(&mut self, id: &str) {
        if let EditBody::Blocks { blocks, deleted } = &mut self.body {
            if let Some(pos) = blocks.iter().position(|b| b.id == id) {
                let removed = blocks.remove(pos);
                if removed.original.is_some() {
                    deleted.push(removed.id);
                }
            }
        }
    }
}

fn conflict_error(remote: SpacePage) -> ApiError {
    ApiError {
        message: "Otra persona cambió esta página mientras editabas.".to_string(),
        status: Some(409),
        remote_page: Some(Box::new(remote)),
    }
}

/// Guarda la edición. Antes de escribir compara la versión del servidor con la base de la
/// edición (concurrencia optimista); un `409` del backend se trata igual. En ambos casos el
/// error trae la página remota y el texto local queda intacto en el editor.
async fn save_session(session: &EditSession) -> Result<SpacePage, ApiError> {
    let client = KyoClient::from_session()?;
    let remote = client.page(&session.space_id, &session.page_id).await?;
    if remote.version != session.base_version && remote.content != session.base_content {
        return Err(conflict_error(remote));
    }

    let result = match &session.body {
        EditBody::Markdown(text) => {
            client.update_page_content(&session.space_id, &session.page_id, text, remote.version).await
        }
        EditBody::Blocks { blocks, deleted } => {
            let now = now_ms();
            let changes = diff_blocks(blocks, deleted, &block_ids(&remote.content), now);
            if changes.is_empty() {
                return Ok(remote);
            }
            let patch = BlockPatch {
                page_id: session.page_id.clone(),
                blocks: changes.blocks.clone(),
                deleted_block_ids: changes.deleted.clone(),
                block_order: changes.order.clone(),
                order_updated_at: now,
            };
            client.patch_page_blocks(&session.space_id, &patch).await.map(|res| {
                let mut page = res.page;
                if page.content.trim().is_empty() {
                    page.content = apply_changes(&remote.content, &changes);
                }
                if res.version > 0 {
                    page.version = res.version;
                }
                page
            })
        }
    };

    match result {
        Err(e) if e.is_conflict() && e.remote_page.is_none() => {
            let remote = client.page(&session.space_id, &session.page_id).await?;
            Err(conflict_error(remote))
        }
        Ok(mut page) => {
            // Respuestas parciales: completa lo que el escritorio necesita para mostrarla.
            if page.id.is_empty() {
                page = SpacePage { version: page.version.max(remote.version + 1), content: page.content, ..remote.clone() };
            }
            if page.content.trim().is_empty() {
                if let EditBody::Markdown(text) = &session.body {
                    page.content = text.clone();
                }
            }
            Ok(page)
        }
        other => other,
    }
}

// ── Canal en vivo ───────────────────────────────────────────────────────────

/// `true` si un mensaje del WebSocket del espacio cambia páginas o el árbol.
fn live_event_changes_content(text: &str) -> bool {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else { return false };
    matches!(
        msg.get("type").and_then(|t| t.as_str()),
        Some(
            "page_saved"
                | "page_blocks_updated"
                | "tree_node_created"
                | "tree_node_updated"
                | "tree_node_deleted"
                | "tree_changed"
        )
    )
}

/// Mantiene abierto el WebSocket del espacio `space_id` hasta que se cierre o el usuario
/// abra otro espacio (`Ok`). Llama a `on_change`, con antirrebote, ante cambios remotos.
async fn run_space_socket(
    space_id: String,
    open_space: Signal<Option<String>>,
    mut live: Signal<bool>,
    mut on_change: impl FnMut(),
) -> Result<(), String> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

    let client = KyoClient::from_session().map_err(|e| e.message)?;
    let ticket = client.ws_ticket().await.map_err(|e| e.message)?;
    let mut request = client
        .space_ws_url(&space_id, &ticket)
        .into_client_request()
        .map_err(|e| e.to_string())?;
    if let Ok(origin) = client.web_origin().parse() {
        request.headers_mut().insert("Origin", origin);
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.map_err(|e| e.to_string())?;
    live.set(true);
    // Lo ocurrido mientras no había canal no llegó por el socket.
    on_change();

    let mut due: Option<Instant> = None;
    let result = loop {
        if open_space.peek().as_deref() != Some(space_id.as_str()) {
            break Ok(());
        }
        if due.is_some_and(|d| Instant::now() >= d) {
            due = None;
            on_change();
        }
        match tokio::time::timeout(Duration::from_millis(400), ws.next()).await {
            Err(_) => {}
            Ok(Some(Ok(Message::Text(text)))) => {
                if live_event_changes_content(text.as_str()) {
                    due.get_or_insert(Instant::now() + Duration::from_millis(500));
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break Err("canal cerrado".to_string()),
            Ok(Some(Err(e))) => break Err(e.to_string()),
            Ok(Some(Ok(_))) => {}
        }
    };
    live.set(false);
    let _ = ws.close(None).await;
    if due.is_some() {
        on_change();
    }
    result
}

/// Espacio de Kyō Web: árbol de páginas, lectura y edición.
#[component]
pub fn SpaceView() -> Element {
    let cloud = use_kyo_cloud();
    let mut active_view = use_context::<Signal<ActiveView>>();
    let mut open_page = cloud.open_page;
    let mut active_context = cloud.active_context;

    let mut detail = use_signal(|| Option::<SpaceDetail>::None);
    let mut error = use_signal(|| Option::<String>::None);
    let mut loading = use_signal(|| false);
    let mut loaded_id = use_signal(|| Option::<String>::None);
    let mut collapsed = use_signal(HashSet::<String>::new);
    let live = use_signal(|| false);
    let mut editing = use_signal(|| Option::<EditSession>::None);
    let mut notice = use_signal(|| Option::<String>::None);
    let mut confirm_discard = use_signal(|| false);

    // Carga el espacio abierto. `silent`: refresco en vivo, conserva lo mostrado si falla.
    let mut load = move |silent: bool| {
        let Some(id) = cloud.open_space.peek().clone() else { return };
        if !silent {
            loading.set(true);
        }
        spawn(async move {
            let res = match KyoClient::from_session() {
                Ok(c) => c.space(&id).await,
                Err(e) => Err(e),
            };
            loading.set(false);
            if cloud.open_space.peek().as_deref() != Some(id.as_str()) {
                return; // El usuario cambió de espacio mientras cargaba.
            }
            match res {
                Ok(d) => {
                    if detail.peek().as_ref() != Some(&d) {
                        detail.set(Some(d));
                    }
                    error.set(None);
                }
                Err(e) if !silent || detail.peek().is_none() => error.set(Some(e.message)),
                Err(_) => {}
            }
        });
    };

    // Recarga al cambiar de espacio.
    use_effect(move || {
        let id = cloud.open_space.read().clone();
        if id.is_some() && *loaded_id.peek() != id {
            loaded_id.set(id);
            detail.set(None);
            error.set(None);
            collapsed.set(HashSet::new());
            editing.set(None);
            notice.set(None);
            load(false);
        }
    });

    // Canal en vivo del espacio, con reconexión exponencial.
    use_future(move || async move {
        let mut backoff = 1u64;
        loop {
            let Some(id) = cloud.open_space.peek().clone() else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let started = Instant::now();
            if run_space_socket(id, cloud.open_space, live, move || load(true)).await.is_ok() {
                backoff = 1;
                continue; // Cambio de espacio: conecta al nuevo de inmediato.
            }
            if started.elapsed() > Duration::from_secs(60) {
                backoff = 1;
            }
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(30);
        }
    });

    // Respaldo: refresco periódico solo mientras el canal en vivo está caído.
    use_future(move || async move {
        loop {
            tokio::time::sleep(Duration::from_secs(LIVE_REFRESH_SECS)).await;
            if !*live.peek() {
                load(true);
            }
        }
    });

    // Avisos efímeros.
    use_effect(move || {
        if notice.read().is_some() {
            spawn(async move {
                tokio::time::sleep(Duration::from_secs(4)).await;
                notice.set(None);
            });
        }
    });

    let mut save = move || {
        let Some(session) = editing.peek().clone() else { return };
        if session.is_saving() {
            return;
        }
        if !session.is_dirty() {
            editing.set(None);
            return;
        }
        if let Some(s) = editing.write().as_mut() {
            s.state = SaveState::Saving;
        }
        spawn(async move {
            let res = save_session(&session).await;
            let mut guard = editing.write();
            let Some(current) = guard.as_mut() else { return };
            if current.page_id != session.page_id {
                return;
            }
            match res {
                Ok(page) => {
                    *guard = None;
                    drop(guard);
                    confirm_discard.set(false);
                    if let Some(d) = detail.write().as_mut() {
                        if let Some(slot) = d.pages.iter_mut().find(|p| p.id == page.id) {
                            slot.content = page.content.clone();
                            slot.version = page.version;
                            if !page.updated_at.is_empty() {
                                slot.updated_at = page.updated_at.clone();
                            }
                        }
                    }
                    notice.set(Some("Guardado en Kyō Web.".to_string()));
                    load(true);
                }
                Err(e) => {
                    current.state = match e.remote_page {
                        Some(remote) if e.is_conflict() => SaveState::Conflict(remote),
                        _ => SaveState::Failed(e.message),
                    };
                }
            }
        });
    };

    let detail_now = detail.read().clone();
    let is_loading = *loading.read();

    let Some(space) = detail_now else {
        return rsx! {
            document::Style { href: "chat-css".to_string(), {CHAT_CSS} }
            div {
                class: "dk-root",
                div {
                    class: "kv-state",
                    if let Some(err) = error.read().clone() {
                        div { class: "dk-hero-icon dk-tone-bad", Icon { d: ICON_ALERT, class: "dk-ic-lg" } }
                        h2 { class: "dk-hero-name", "No se pudo abrir el espacio" }
                        p { class: "dk-muted", "{err}" }
                        button { class: "dk-btn dk-btn-secondary", onclick: move |_| load(false), Icon { d: ICON_REFRESH } "Reintentar" }
                    } else if cloud.open_space.read().is_none() {
                        h2 { class: "dk-hero-name", "Ningún espacio abierto" }
                        p { class: "dk-muted", "Elige un espacio de Kyō Web en la barra lateral." }
                    } else {
                        div { class: "dk-hero-icon dk-tone-info", Icon { d: ICON_REFRESH, class: "dk-ic-lg animate-spin" } }
                        p { class: "dk-muted", "Cargando espacio desde Kyō Web..." }
                    }
                }
            }
        };
    };

    let collapsed_now = collapsed.read().clone();
    let rows = flatten_tree(&space.pages, &collapsed_now);
    let selected_id = open_page
        .read()
        .clone()
        .filter(|id| space.pages.iter().any(|p| &p.id == id))
        .or_else(|| rows.iter().find(|r| is_readable(&r.page)).map(|r| r.page.id.clone()));
    let selected = selected_id.as_ref().and_then(|id| space.pages.iter().find(|p| &p.id == id)).cloned();
    let trail = selected.as_ref().map(|p| breadcrumb(&space.pages, p)).unwrap_or_default();
    let meta = space.meta.clone();
    let page_count = space.pages.iter().filter(|p| is_readable(p)).count();
    let context_res = CloudResource::from(&meta);
    let can_edit_space = role_can_edit(&meta.my_role);
    let is_live = *live.read();

    let session_now = editing.read().clone();
    let edit_dirty = session_now.as_ref().map(EditSession::is_dirty).unwrap_or(false);
    // Edición de la página seleccionada (si la hay).
    let session_here = session_now.filter(|s| selected.as_ref().map(|p| p.id == s.page_id).unwrap_or(false));
    let html = match (&selected, &session_here) {
        (Some(p), None) => page_content_to_html(&p.content),
        _ => String::new(),
    };

    rsx! {
        document::Style { href: "chat-css".to_string(), {CHAT_CSS} }
        div {
            class: "dk-root",

            header {
                class: "dk-topbar kv-topbar",
                div {
                    class: "kv-title",
                    span { class: "kv-emoji", if meta.icon.is_empty() { "🗂️" } else { "{meta.icon}" } }
                    div {
                        class: "kv-title-text",
                        h1 { class: "dk-topbar-title", "{meta.name}" }
                        if !meta.description.is_empty() {
                            span { class: "dk-muted kv-ellipsis", "{meta.description}" }
                        }
                    }
                }
                div {
                    class: "kv-actions",
                    span {
                        class: if is_live { "dk-chip kv-live is-on" } else { "dk-chip kv-live" },
                        title: if is_live { "Conectado al canal en vivo del espacio" } else { "Sin canal en vivo: actualización periódica" },
                        span { class: "kv-live-dot" }
                        if is_live { "En vivo" } else { "Sin conexión en vivo" }
                    }
                    if !can_edit_space {
                        span { class: "dk-chip", title: "Tu rol no permite editar este espacio", Icon { d: ICON_EYE, class: "dk-ic-xs" } "Solo lectura" }
                    }
                    if !meta.my_role.is_empty() {
                        span { class: "dk-chip dk-chip-accent", "{meta.my_role.to_uppercase()}" }
                    }
                    if meta.collaborators_count > 0 {
                        span { class: "dk-chip", Icon { d: ICON_USERS, class: "dk-ic-xs" } "{meta.collaborators_count}" }
                    }
                    button {
                        class: "dk-icon-btn",
                        title: "Actualizar",
                        disabled: is_loading,
                        onclick: move |_| load(false),
                        Icon { d: ICON_REFRESH, class: if is_loading { "dk-ic animate-spin" } else { "dk-ic" } }
                    }
                    button {
                        class: "dk-btn dk-btn-secondary dk-btn-xs",
                        onclick: move |_| open_in_browser(KYO_WEB_URL),
                        "Abrir en Kyō Web"
                        Icon { d: ICON_EXTERNAL, class: "dk-ic-sm" }
                    }
                    button {
                        class: "dk-btn dk-btn-primary dk-btn-xs",
                        onclick: move |_| {
                            active_context.set(Some(context_res.clone()));
                            active_view.set(ActiveView::Chat);
                        },
                        Icon { d: ICON_CHAT, class: "dk-ic-sm" }
                        "Chatear con este espacio"
                    }
                }
            }

            div {
                class: "kv-body",

                // Árbol de páginas
                nav {
                    class: "kv-tree",
                    div { class: "kv-tree-head", span { class: "dk-eyebrow", "Páginas" } span { class: "workspace-badge", "{page_count}" } }
                    if rows.is_empty() {
                        p { class: "dk-muted kv-pad", "Este espacio aún no tiene páginas." }
                    }
                    for row in rows.iter() {
                        {
                            let id = row.page.id.clone();
                            let toggle_id = row.page.id.clone();
                            let is_sel = selected_id.as_deref() == Some(row.page.id.as_str());
                            let readable = is_readable(&row.page);
                            let is_open = !collapsed_now.contains(&row.page.id);
                            let indent = 8 + row.depth * 14;
                            let title = if row.page.title.trim().is_empty() { "Sin título".to_string() } else { row.page.title.clone() };
                            let row_class = if !readable { "kv-tree-row is-group" } else if is_sel { "kv-tree-row is-active" } else { "kv-tree-row" };
                            rsx! {
                                div {
                                    key: "{row.page.id}",
                                    class: "{row_class}",
                                    style: "padding-left: {indent}px;",
                                    if row.has_children {
                                        button {
                                            class: "kv-tree-toggle",
                                            title: if is_open { "Contraer" } else { "Expandir" },
                                            onclick: move |_| {
                                                let mut set = collapsed.write();
                                                if !set.remove(&toggle_id) {
                                                    set.insert(toggle_id.clone());
                                                }
                                            },
                                            Icon { d: ICON_CHEVRON, class: if is_open { "dk-ic-xs dk-chevron is-open" } else { "dk-ic-xs dk-chevron" } }
                                        }
                                    } else {
                                        span { class: "kv-tree-spacer" }
                                    }
                                    button {
                                        class: "kv-tree-label",
                                        disabled: !readable,
                                        onclick: move |_| {
                                            let editing_other = editing.peek().as_ref().map(|s| s.page_id != id).unwrap_or(false);
                                            if editing_other {
                                                if edit_dirty {
                                                    notice.set(Some("Guarda o cancela tus cambios antes de abrir otra página.".to_string()));
                                                    return;
                                                }
                                                editing.set(None);
                                            }
                                            open_page.set(Some(id.clone()));
                                        },
                                        if !row.page.icon.is_empty() {
                                            span { class: "kv-tree-icon", "{row.page.icon}" }
                                        } else if readable {
                                            Icon { d: ICON_PAGE, class: "dk-ic-sm kv-tree-glyph" }
                                        }
                                        span { class: "kv-ellipsis", "{title}" }
                                    }
                                }
                            }
                        }
                    }
                }

                // Contenido de la página
                main {
                    class: "kv-page-scroll",
                    if let Some(msg) = notice.read().clone() {
                        div { class: "kv-toast", role: "status", "{msg}" }
                    }
                    if let Some(page) = selected.clone() {
                        article {
                            class: "kv-page",
                            onkeydown: move |e: KeyboardEvent| {
                                let ctrl = e.modifiers().ctrl() || e.modifiers().meta();
                                if ctrl && e.key() == Key::Character("s".into()) && editing.peek().is_some() {
                                    e.prevent_default();
                                    save();
                                }
                            },
                            if !trail.is_empty() {
                                div { class: "kv-breadcrumb", "{trail.join(\" / \")}" }
                            }
                            h1 {
                                class: "kv-page-title",
                                if !page.icon.is_empty() { span { class: "kv-emoji", "{page.icon}" } }
                                if page.title.trim().is_empty() { "Sin título" } else { "{page.title}" }
                            }
                            div {
                                class: "kv-page-meta",
                                span {
                                    "Actualizada {short_datetime(&page.updated_at)}"
                                    if page.version > 0 { " · versión {page.version}" }
                                }
                                if session_here.is_none() && can_edit_space && page.can_edit != Some(false) {
                                    button {
                                        class: "dk-btn dk-btn-secondary dk-btn-xs",
                                        onclick: {
                                            let page = page.clone();
                                            let space_id = meta.id.clone();
                                            move |_| {
                                                confirm_discard.set(false);
                                                editing.set(Some(EditSession::start(&space_id, &page)));
                                            }
                                        },
                                        Icon { d: ICON_EDIT, class: "dk-ic-sm" }
                                        "Editar"
                                    }
                                }
                            }

                            if let Some(session) = session_here.clone() {
                                EditPanel {
                                    session: session.clone(),
                                    remote_version: page.version,
                                    editing,
                                    confirm_discard,
                                    on_save: move |_| save(),
                                    on_take_remote: move |remote: SpacePage| {
                                        editing.set(None);
                                        confirm_discard.set(false);
                                        if let Some(d) = detail.write().as_mut() {
                                            if let Some(slot) = d.pages.iter_mut().find(|p| p.id == remote.id) {
                                                slot.content = remote.content.clone();
                                                slot.version = remote.version;
                                            }
                                        }
                                        load(true);
                                    },
                                }
                            } else if page.content.trim().is_empty() {
                                p { class: "dk-muted", "Página vacía." }
                            } else {
                                div { class: "kyo-prose", dangerous_inner_html: "{html}" }
                            }
                        }
                    } else {
                        div {
                            class: "kv-state",
                            p { class: "dk-muted", "Selecciona una página del árbol." }
                        }
                    }
                }
            }
        }
    }
}

/// Editor de la página abierta: barra de guardado, avisos de conflicto y cuerpo editable.
#[component]
fn EditPanel(
    session: EditSession,
    /// Versión de la página según el último refresco del espacio.
    remote_version: u64,
    editing: Signal<Option<EditSession>>,
    confirm_discard: Signal<bool>,
    on_save: EventHandler<()>,
    on_take_remote: EventHandler<SpacePage>,
) -> Element {
    let mut editing = editing;
    let mut confirm_discard = confirm_discard;
    let saving = session.is_saving();
    let dirty = session.is_dirty();
    let remote_moved = remote_version != session.base_version && !saving;
    let status = match &session.state {
        SaveState::Saving => "Guardando…",
        _ if dirty => "Cambios sin guardar",
        _ => "Sin cambios",
    };

    rsx! {
        div {
            class: "kv-edit",
            div {
                class: "kv-edit-bar",
                span { class: if dirty { "kv-edit-status is-dirty" } else { "kv-edit-status" }, "{status}" }
                span { class: "dk-muted kv-edit-hint", "Ctrl+S guarda · **negrita** · *cursiva* · `código` · [texto](https://…)" }
                div {
                    class: "kv-actions",
                    if *confirm_discard.read() {
                        span { class: "dk-muted", "¿Descartar los cambios?" }
                        button {
                            class: "dk-btn dk-btn-danger dk-btn-xs",
                            onclick: move |_| {
                                confirm_discard.set(false);
                                editing.set(None);
                            },
                            "Descartar"
                        }
                        button { class: "dk-btn dk-btn-secondary dk-btn-xs", onclick: move |_| confirm_discard.set(false), "Seguir editando" }
                    } else {
                        button {
                            class: "dk-btn dk-btn-secondary dk-btn-xs",
                            disabled: saving,
                            onclick: move |_| {
                                if dirty {
                                    confirm_discard.set(true);
                                } else {
                                    editing.set(None);
                                }
                            },
                            Icon { d: ICON_X, class: "dk-ic-sm" }
                            "Cancelar"
                        }
                        button {
                            class: "dk-btn dk-btn-primary dk-btn-xs",
                            disabled: saving || !dirty,
                            onclick: move |_| on_save.call(()),
                            Icon { d: if saving { ICON_REFRESH } else { ICON_CHECK }, class: if saving { "dk-ic-sm animate-spin" } else { "dk-ic-sm" } }
                            "Guardar"
                        }
                    }
                }
            }

            match session.state.clone() {
                SaveState::Conflict(remote) => {
                    let remote_html = page_content_to_html(&remote.content);
                    let mine = remote.clone();
                    let theirs = (*remote).clone();
                    rsx! {
                        div {
                            class: "kv-banner is-bad",
                            role: "alert",
                            div {
                                class: "kv-banner-text",
                                strong { "Conflicto: la página cambió en Kyō Web (versión {remote.version})." }
                                span { " Tu texto sigue aquí, sin guardar. Elige qué conservar." }
                            }
                            div {
                                class: "kv-actions",
                                button {
                                    class: "dk-btn dk-btn-primary dk-btn-xs",
                                    onclick: move |_| {
                                        if let Some(s) = editing.write().as_mut() {
                                            s.rebase(&mine);
                                        }
                                        on_save.call(());
                                    },
                                    "Guardar mi versión"
                                }
                                button {
                                    class: "dk-btn dk-btn-danger dk-btn-xs",
                                    onclick: move |_| on_take_remote.call(theirs.clone()),
                                    "Descartar la mía"
                                }
                            }
                            details {
                                class: "kv-banner-details",
                                summary { "Ver la versión de Kyō Web" }
                                div { class: "kyo-prose", dangerous_inner_html: "{remote_html}" }
                            }
                        }
                    }
                }
                SaveState::Failed(msg) => rsx! {
                    div {
                        class: "kv-banner is-bad",
                        role: "alert",
                        div { class: "kv-banner-text", strong { "No se pudo guardar. " } span { "{msg}" } }
                        div {
                            class: "kv-actions",
                            button { class: "dk-btn dk-btn-secondary dk-btn-xs", onclick: move |_| on_save.call(()), Icon { d: ICON_REFRESH, class: "dk-ic-sm" } "Reintentar" }
                        }
                    }
                },
                _ if remote_moved => rsx! {
                    div {
                        class: "kv-banner is-warn",
                        div {
                            class: "kv-banner-text",
                            "Esta página cambió en Kyō Web mientras editabas (versión {remote_version}). Al guardar podrás elegir qué versión conservar."
                        }
                    }
                },
                _ => rsx! {},
            }

            match session.body.clone() {
                EditBody::Markdown(text) => {
                    let rows = text.lines().count().clamp(12, 60);
                    rsx! {
                        textarea {
                            class: "kv-edit-area kv-edit-md",
                            rows: "{rows}",
                            readonly: saving,
                            spellcheck: "true",
                            placeholder: "Escribe en markdown…",
                            value: "{text}",
                            oninput: move |e| {
                                if let Some(s) = editing.write().as_mut() {
                                    s.body = EditBody::Markdown(e.value());
                                }
                            },
                        }
                    }
                }
                EditBody::Blocks { blocks, .. } => rsx! {
                    div {
                        class: "kv-edit-blocks",
                        for block in blocks.into_iter() {
                            EditBlockRow { key: "{block.id}", block, saving, editing }
                        }
                        button {
                            class: "kv-edit-add",
                            disabled: saving,
                            onclick: move |_| {
                                if let Some(s) = editing.write().as_mut() {
                                    s.insert_paragraph_after(None);
                                }
                            },
                            Icon { d: ICON_PLUS, class: "dk-ic-sm" }
                            "Añadir párrafo"
                        }
                    }
                },
            }
        }
    }
}

/// Un bloque en el editor: `textarea` si es de texto, vista previa intacta si no.
#[component]
fn EditBlockRow(block: EditBlock, saving: bool, editing: Signal<Option<EditSession>>) -> Element {
    let mut editing = editing;
    let id = block.id.clone();
    let id_add = block.id.clone();
    let id_remove = block.id.clone();
    let label = match block.kind.as_str() {
        "heading" => "Título",
        "paragraph" => "Párrafo",
        "quote" => "Cita",
        "callout" => "Aviso",
        "code" => "Código",
        "list" => "Lista",
        other => other,
    };

    if !block.editable {
        return rsx! {
            div {
                class: "kv-edit-block is-locked",
                div { class: "kv-edit-kind", "{label}" span { class: "dk-muted", " · se conserva sin cambios, edítalo en Kyō Web" } }
                div { class: "kyo-prose", dangerous_inner_html: "{block.preview_html}" }
            }
        };
    }

    let area_class = match block.kind.as_str() {
        "heading" => "kv-edit-area is-heading",
        "code" => "kv-edit-area is-code",
        _ => "kv-edit-area",
    };
    let block_class = if block.is_dirty() { "kv-edit-block is-dirty" } else { "kv-edit-block" };
    rsx! {
        div {
            class: "{block_class}",
            div {
                class: "kv-edit-kind",
                "{label}"
                div {
                    class: "kv-edit-tools",
                    button {
                        class: "dk-icon-btn",
                        title: "Insertar párrafo debajo",
                        disabled: saving,
                        onclick: move |_| {
                            if let Some(s) = editing.write().as_mut() {
                                s.insert_paragraph_after(Some(&id_add));
                            }
                        },
                        Icon { d: ICON_PLUS, class: "dk-ic-xs" }
                    }
                    button {
                        class: "dk-icon-btn",
                        title: "Eliminar bloque",
                        disabled: saving,
                        onclick: move |_| {
                            if let Some(s) = editing.write().as_mut() {
                                s.remove_block(&id_remove);
                            }
                        },
                        Icon { d: ICON_X, class: "dk-ic-xs" }
                    }
                }
            }
            textarea {
                class: "{area_class}",
                rows: "{block.rows()}",
                readonly: saving,
                spellcheck: if block.kind == "code" { "false" } else { "true" },
                placeholder: if block.kind == "list" { "Un elemento por línea ([x] marca tareas hechas)" } else { "Escribe…" },
                value: "{block.text}",
                oninput: move |e| {
                    if let Some(s) = editing.write().as_mut() {
                        s.set_block_text(&id, e.value());
                    }
                },
            }
        }
    }
}

/// Bóveda de Kyō Web en solo lectura: carpetas y archivos.
#[component]
pub fn VaultView() -> Element {
    let cloud = use_kyo_cloud();
    let mut active_view = use_context::<Signal<ActiveView>>();
    let mut active_context = cloud.active_context;

    let mut detail = use_signal(|| Option::<VaultDetail>::None);
    let mut error = use_signal(|| Option::<String>::None);
    let mut loading = use_signal(|| false);
    let mut loaded_id = use_signal(|| Option::<String>::None);
    let mut folder_filter = use_signal(|| Option::<String>::None);

    let mut load = move |silent: bool| {
        let Some(id) = cloud.open_vault.peek().clone() else { return };
        if !silent {
            loading.set(true);
        }
        spawn(async move {
            let res = match KyoClient::from_session() {
                Ok(c) => c.vault(&id).await,
                Err(e) => Err(e),
            };
            loading.set(false);
            if cloud.open_vault.peek().as_deref() != Some(id.as_str()) {
                return;
            }
            match res {
                Ok(d) => {
                    if detail.peek().as_ref() != Some(&d) {
                        detail.set(Some(d));
                    }
                    error.set(None);
                }
                Err(e) if !silent || detail.peek().is_none() => error.set(Some(e.message)),
                Err(_) => {}
            }
        });
    };

    use_effect(move || {
        let id = cloud.open_vault.read().clone();
        if id.is_some() && *loaded_id.peek() != id {
            loaded_id.set(id);
            detail.set(None);
            error.set(None);
            folder_filter.set(None);
            load(false);
        }
    });

    use_future(move || async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(LIVE_REFRESH_SECS)).await;
            load(true);
        }
    });

    let detail_now = detail.read().clone();
    let is_loading = *loading.read();

    let Some(vault) = detail_now else {
        return rsx! {
            document::Style { href: "chat-css".to_string(), {CHAT_CSS} }
            div {
                class: "dk-root",
                div {
                    class: "kv-state",
                    if let Some(err) = error.read().clone() {
                        div { class: "dk-hero-icon dk-tone-bad", Icon { d: ICON_ALERT, class: "dk-ic-lg" } }
                        h2 { class: "dk-hero-name", "No se pudo abrir la bóveda" }
                        p { class: "dk-muted", "{err}" }
                        button { class: "dk-btn dk-btn-secondary", onclick: move |_| load(false), Icon { d: ICON_REFRESH } "Reintentar" }
                    } else if cloud.open_vault.read().is_none() {
                        h2 { class: "dk-hero-name", "Ninguna bóveda abierta" }
                        p { class: "dk-muted", "Elige una bóveda de Kyō Web en la barra lateral." }
                    } else {
                        div { class: "dk-hero-icon dk-tone-info", Icon { d: ICON_REFRESH, class: "dk-ic-lg animate-spin" } }
                        p { class: "dk-muted", "Cargando bóveda desde Kyō Web..." }
                    }
                }
            }
        };
    };

    let info = vault.vault.clone();
    let filter_now = folder_filter.read().clone();
    let mut files: Vec<_> = vault
        .files
        .iter()
        .filter(|f| filter_now.is_none() || f.folder_id == filter_now)
        .cloned()
        .collect();
    files.sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    let context_res = CloudResource::from(&info);
    let size_label = format_bytes(info.size_bytes);

    rsx! {
        document::Style { href: "chat-css".to_string(), {CHAT_CSS} }
        div {
            class: "dk-root",

            header {
                class: "dk-topbar kv-topbar",
                div {
                    class: "kv-title",
                    span { class: "kv-emoji", if info.icon.is_empty() { "📁" } else { "{info.icon}" } }
                    div {
                        class: "kv-title-text",
                        h1 { class: "dk-topbar-title", "{info.name}" }
                        span { class: "dk-muted", "{info.file_count} archivos · {size_label}" }
                    }
                }
                div {
                    class: "kv-actions",
                    span { class: "dk-chip", Icon { d: ICON_EYE, class: "dk-ic-xs" } "Solo lectura" }
                    if !info.status.is_empty() {
                        span { class: "dk-chip dk-chip-ok", "{info.status}" }
                    }
                    button {
                        class: "dk-icon-btn",
                        title: "Actualizar",
                        disabled: is_loading,
                        onclick: move |_| load(false),
                        Icon { d: ICON_REFRESH, class: if is_loading { "dk-ic animate-spin" } else { "dk-ic" } }
                    }
                    button {
                        class: "dk-btn dk-btn-primary dk-btn-xs",
                        onclick: move |_| {
                            active_context.set(Some(context_res.clone()));
                            active_view.set(ActiveView::Chat);
                        },
                        Icon { d: ICON_CHAT, class: "dk-ic-sm" }
                        "Usar en Nuevo Chat"
                    }
                }
            }

            main {
                class: "dk-scroll",
                div {
                    class: "dashboard-canvas",
                    if !info.description.is_empty() {
                        p { class: "dk-body", "{info.description}" }
                    }

                    if !vault.folders.is_empty() {
                        div {
                            class: "dk-res-chips",
                            button {
                                class: if filter_now.is_none() { "dk-res-chip kv-chip-active" } else { "dk-res-chip" },
                                onclick: move |_| folder_filter.set(None),
                                "Todos"
                            }
                            for folder in vault.folders.iter() {
                                {
                                    let fid = folder.id.clone();
                                    let active = filter_now.as_deref() == Some(folder.id.as_str());
                                    rsx! {
                                        button {
                                            key: "{folder.id}",
                                            class: if active { "dk-res-chip kv-chip-active" } else { "dk-res-chip" },
                                            onclick: move |_| folder_filter.set(Some(fid.clone())),
                                            Icon { d: ICON_FOLDER, class: "dk-ic-xs" }
                                            " {folder.name}"
                                        }
                                    }
                                }
                            }
                        }
                    }

                    section {
                        class: "dk-card kv-table-card",
                        if files.is_empty() {
                            div {
                                class: "kv-state kv-state-inline",
                                div { class: "dk-hero-icon dk-tone-off", Icon { d: ICON_VAULT, class: "dk-ic-lg" } }
                                p { class: "dk-muted", "Esta bóveda no tiene archivos." }
                            }
                        } else {
                            table {
                                class: "kv-table",
                                thead {
                                    tr {
                                        th { "Nombre" }
                                        th { "Tipo" }
                                        th { class: "kv-num", "Tamaño" }
                                        th { "Actualizado" }
                                    }
                                }
                                tbody {
                                    for file in files.iter() {
                                        tr {
                                            key: "{file.id}",
                                            td {
                                                span {
                                                    class: "kv-file-name",
                                                    Icon { d: ICON_FILE, class: "dk-ic-sm kv-tree-glyph" }
                                                    span { class: "kv-ellipsis", "{file.name}" }
                                                    if file.pinned { span { class: "dk-chip", "Fijado" } }
                                                }
                                            }
                                            td { class: "dk-muted", if file.kind.is_empty() { "{file.ext}" } else { "{file.kind}" } }
                                            td { class: "kv-num dk-mono", "{format_bytes(file.size)}" }
                                            td { class: "dk-muted dk-mono", "{short_datetime(&file.updated_at)}" }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(id: &str, parent: Option<&str>, position: i64) -> SpacePage {
        SpacePage {
            id: id.into(),
            parent_id: parent.map(Into::into),
            title: id.into(),
            position,
            kind: "page".into(),
            ..Default::default()
        }
    }

    #[test]
    fn tree_orders_and_collapses() {
        let pages = vec![page("b", None, 1), page("a", None, 0), page("a2", Some("a"), 1), page("a1", Some("a"), 0)];
        let rows = flatten_tree(&pages, &HashSet::new());
        let ids: Vec<_> = rows.iter().map(|r| (r.page.id.as_str(), r.depth)).collect();
        assert_eq!(ids, vec![("a", 0), ("a1", 1), ("a2", 1), ("b", 0)]);

        let collapsed: HashSet<String> = ["a".to_string()].into();
        let rows = flatten_tree(&pages, &collapsed);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].has_children);
    }

    #[test]
    fn live_events_that_reload() {
        assert!(live_event_changes_content(r#"{"type":"page_saved","data":{"page_id":"a","version":3}}"#));
        assert!(live_event_changes_content(r#"{"type":"page_blocks_updated","data":{"seq":4}}"#));
        assert!(live_event_changes_content(r#"{"type":"tree_changed","data":{}}"#));
        assert!(!live_event_changes_content(r#"{"type":"presence_move","data":{}}"#));
        assert!(!live_event_changes_content(r#"{"type":"block_input","data":{}}"#));
        assert!(!live_event_changes_content("no-json"));
    }

    #[test]
    fn edit_session_tracks_dirty_state_and_rebase() {
        let mut md = SpacePage { id: "p".into(), content: "# Hola".into(), version: 3, ..Default::default() };
        let mut s = EditSession::start("s", &md);
        assert!(matches!(s.body, EditBody::Markdown(_)));
        assert!(!s.is_dirty());
        s.body = EditBody::Markdown("# Hola mundo".into());
        assert!(s.is_dirty());
        md.version = 5;
        md.content = "# Remoto".into();
        s.rebase(&md);
        assert_eq!((s.base_version, s.base_content.as_str()), (5, "# Remoto"));
        assert_eq!(s.body, EditBody::Markdown("# Hola mundo".into()), "rebase conserva el texto local");

        let blocks = SpacePage {
            id: "b".into(),
            content: r#"[{"id":"x1","kind":"paragraph","text":"a"},{"id":"x2","kind":"divider"}]"#.into(),
            ..Default::default()
        };
        let mut s = EditSession::start("s", &blocks);
        assert!(!s.is_dirty());
        s.remove_block("x2");
        assert!(s.is_dirty(), "borrar un bloque es un cambio");
        s.insert_paragraph_after(Some("x1"));
        let EditBody::Blocks { blocks, deleted } = &s.body else { panic!() };
        assert_eq!(blocks.len(), 2);
        assert_eq!(deleted, &vec!["x2".to_string()]);
    }

    /// Prueba contra el backend real. Escribe en la página indicada, así que debe ser una
    /// página desechable: `KYO_PROBE_SPACE=... KYO_PROBE_PAGE=... cargo test -p ui -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_backend_save_and_conflicts() {
        let (Ok(space), Ok(page_id)) = (std::env::var("KYO_PROBE_SPACE"), std::env::var("KYO_PROBE_PAGE")) else {
            panic!("define KYO_PROBE_SPACE y KYO_PROBE_PAGE");
        };
        let client = KyoClient::from_session().unwrap();

        // 1. Página de bloques: un bloque editado y un párrafo nuevo; el resto intacto.
        let seed = r#"[{"id":"keepT00001","kind":"table","rows":[["a","b"]]},{"id":"editP00001","kind":"paragraph","text":"antes <strong>fuerte</strong>"}]"#;
        let base = client.page(&space, &page_id).await.unwrap();
        client.update_page_content(&space, &page_id, seed, base.version).await.unwrap();
        let page = client.page(&space, &page_id).await.unwrap();
        let mut s = EditSession::start(&space, &page);
        s.set_block_text("editP00001", "después **fuerte**".into());
        s.insert_paragraph_after(Some("editP00001"));
        let EditBody::Blocks { blocks, .. } = &mut s.body else { panic!("debería ser de bloques") };
        blocks.last_mut().unwrap().text = "nuevo desde escritorio".into();
        let saved = save_session(&s).await.unwrap();
        let remote = client.page(&space, &page_id).await.unwrap();
        assert_eq!(saved.version, remote.version);
        let got = parse_blocks(&remote.content).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], serde_json::json!({"id":"keepT00001","kind":"table","rows":[["a","b"]]}), "la tabla no se toca");
        assert_eq!(got[1]["text"], "después <strong>fuerte</strong>");
        assert_eq!(got[2]["text"], "nuevo desde escritorio");

        // 2. Conflicto en bloques: otro cliente guarda mientras editamos.
        let mut s = EditSession::start(&space, &remote);
        s.set_block_text("editP00001", "mi texto local".into());
        let other = BlockPatch {
            page_id: page_id.clone(),
            blocks: vec![serde_json::json!({"id":"editP00001","kind":"paragraph","text":"texto remoto","updated_at":now_ms()})],
            deleted_block_ids: vec![],
            block_order: block_ids(&remote.content),
            order_updated_at: now_ms(),
        };
        client.patch_page_blocks(&space, &other).await.unwrap();
        let err = save_session(&s).await.unwrap_err();
        assert!(err.is_conflict());
        let theirs = err.remote_page.expect("trae la página remota");
        assert!(theirs.content.contains("texto remoto"));
        s.rebase(&theirs);
        save_session(&s).await.unwrap();
        assert!(client.page(&space, &page_id).await.unwrap().content.contains("mi texto local"));

        // 3. Markdown, con conflicto detectado por el backend (`version` en el PUT).
        let cur = client.page(&space, &page_id).await.unwrap();
        let md = client.update_page_content(&space, &page_id, "# Probe\n\nmarkdown", cur.version).await.unwrap();
        let mut s = EditSession::start(&space, &md);
        s.body = EditBody::Markdown("# Probe\n\nmarkdown editado".into());
        let stale = client.update_page_content(&space, &page_id, "otro", md.version - 1).await.unwrap_err();
        assert!(stale.is_conflict() && stale.remote_page.is_some(), "PUT con versión vieja → 409");
        let saved = save_session(&s).await.unwrap();
        assert_eq!(saved.content, "# Probe\n\nmarkdown editado");
    }

    #[test]
    fn orphan_pages_become_roots() {
        let pages = vec![page("x", Some("missing"), 0)];
        assert_eq!(flatten_tree(&pages, &HashSet::new()).len(), 1);
    }
}
