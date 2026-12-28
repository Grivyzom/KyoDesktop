//! Conversaciones del chat: varias abiertas a la vez, guardadas en `<datos de Kyo>/chats/<id>.json`.
//!
//! Cada una es general o está vinculada a un proyecto local, o a un espacio o bóveda de Kyō Web.
//! Viven en la raíz de la app: siguen respondiendo aunque se cambie de vista o de conversación.

use crate::chat::{Message, MessageStatus, Role};
use crate::chat_agent::ChatAgent;
use crate::dashboard::{CloudResource, CloudResourceKind, KyoCloud};
use dioxus::core::{spawn_forever, ScopeId, Task};
use dioxus::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// De qué trata una conversación.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatLink {
    #[default]
    General,
    /// Carpeta de este equipo.
    Project { root: String, name: String },
    Space { id: String, name: String },
    Vault { id: String, name: String },
}

impl ChatLink {
    /// Identidad estable: el nombre puede cambiar y una misma ruta escribirse de varias formas.
    pub fn key(&self) -> String {
        match self {
            Self::General => "general".into(),
            Self::Project { root, .. } => format!("project:{}", same_path(root)),
            Self::Space { id, .. } => format!("space:{id}"),
            Self::Vault { id, .. } => format!("vault:{id}"),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::General => "General",
            Self::Project { name, .. } | Self::Space { name, .. } | Self::Vault { name, .. } => name,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Project { .. })
    }

    pub fn folder(root: &str) -> Self {
        let root = plain(root).to_string();
        let name = Path::new(&root).file_name().map(|n| n.to_string_lossy().into_owned());
        Self::Project { name: name.unwrap_or_else(|| root.clone()), root }
    }

    /// Para la IA de Kyō, que solo recibe texto.
    pub fn context_line(&self) -> Option<String> {
        match self {
            Self::General => None,
            Self::Project { name, .. } => Some(format!("[Contexto: la conversación trata sobre el proyecto «{name}».]")),
            Self::Space { name, id } => {
                Some(format!("[Contexto: la conversación trata sobre el espacio de Kyō «{name}» (id {id}).]"))
            }
            Self::Vault { name, id } => {
                Some(format!("[Contexto: la conversación trata sobre la bóveda de Kyō «{name}» (id {id}).]"))
            }
        }
    }
}

impl From<&CloudResource> for ChatLink {
    fn from(r: &CloudResource) -> Self {
        // Una bóveda local es una carpeta de este equipo.
        if crate::vault::is_local_vault_id(&r.id) {
            if let Some(v) = crate::vault::load_local_vault_records().into_iter().find(|v| v.id == r.id) {
                return Self::Project { root: v.root_path, name: v.name };
            }
        }
        match r.kind {
            CloudResourceKind::Space => Self::Space { id: r.id.clone(), name: r.name.clone() },
            CloudResourceKind::Vault => Self::Vault { id: r.id.clone(), name: r.name.clone() },
        }
    }
}

fn plain(path: &str) -> &str {
    path.strip_prefix(r"\\?\").filter(|p| !p.starts_with("UNC\\")).unwrap_or(path)
}

fn same_path(path: &str) -> String {
    let path = plain(path);
    if cfg!(windows) {
        path.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    } else {
        path.trim_end_matches('/').to_string()
    }
}

/// Proyectos de este equipo a los que se puede vincular una conversación. Lee del disco.
pub fn local_projects() -> Vec<ChatLink> {
    crate::kyo_cli::list_registered_roots()
        .into_iter()
        .filter(|r| Path::new(r).is_dir())
        .map(|root| {
            let path = Path::new(&root);
            let name = crate::kyo_cli::project_name(path, &crate::kyo_cli::project_ref(path));
            ChatLink::Project { root: plain(&root).to_string(), name }
        })
        .collect()
}

/// Espacios y bóvedas de la cuenta conectada.
pub fn cloud_links(cloud: &KyoCloud) -> Vec<ChatLink> {
    let Some(account) = cloud.account() else { return Vec::new() };
    account.spaces.iter().chain(&account.vaults).map(ChatLink::from).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatMeta {
    pub id: u64,
    pub title: String,
    pub link: ChatLink,
    /// Segundos Unix del último mensaje.
    pub updated_at: u64,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    id: u64,
    title: String,
    #[serde(default)]
    link: ChatLink,
    messages: Vec<Message>,
}

impl Saved {
    fn meta(&self) -> ChatMeta {
        ChatMeta {
            id: self.id,
            title: self.title.clone(),
            link: self.link.clone(),
            updated_at: self.messages.last().map_or(0, |m| m.timestamp),
        }
    }
}

/// Conversación abierta.
#[derive(Clone, Copy, PartialEq)]
pub struct OpenChat {
    pub id: u64,
    /// Vacío hasta el primer mensaje.
    pub title: Signal<String>,
    pub link: Signal<ChatLink>,
    pub messages: Signal<Vec<Message>>,
    pub draft: Signal<String>,
    pub is_generating: Signal<bool>,
    pub task: Signal<Option<Task>>,
    pub agent: ChatAgent,
}

impl OpenChat {
    fn new(id: u64, title: String, link: ChatLink, messages: Vec<Message>) -> Self {
        // En la raíz: la vista que la abrió puede desaparecer antes.
        fn root<T: 'static>(value: T) -> Signal<T> {
            Signal::new_in_scope(value, ScopeId::ROOT)
        }
        Self {
            id,
            title: root(title),
            link: root(link),
            messages: root(messages),
            draft: root(String::new()),
            is_generating: root(false),
            task: root(None),
            agent: ChatAgent::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Chats {
    /// Guardadas, de la más reciente a la más antigua.
    list: Signal<Vec<ChatMeta>>,
    open: Signal<Vec<OpenChat>>,
    current: Signal<OpenChat>,
    pub problem: Signal<Option<String>>,
}

impl Chats {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let first = OpenChat::new(new_id(), String::new(), ChatLink::General, Vec::new());
        Self {
            list: Signal::new_in_scope(Vec::new(), ScopeId::ROOT),
            open: Signal::new_in_scope(vec![first], ScopeId::ROOT),
            current: Signal::new_in_scope(first, ScopeId::ROOT),
            problem: Signal::new_in_scope(None, ScopeId::ROOT),
        }
    }

    /// Lee las conversaciones guardadas sin bloquear la interfaz.
    pub fn load(mut self) {
        spawn_forever(async move {
            let Some(dir) = dir() else { return };
            let Ok(found) = tokio::task::spawn_blocking(move || read_all(&dir)).await else { return };
            let mut list = self.list.write();
            for meta in found {
                if !list.iter().any(|m| m.id == meta.id) {
                    list.push(meta);
                }
            }
            sort(&mut list);
        });
    }

    pub fn list(&self) -> Vec<ChatMeta> {
        self.list.read().clone()
    }

    pub fn current(&self) -> OpenChat {
        *self.current.read()
    }

    pub fn find_open(&self, id: u64) -> Option<OpenChat> {
        self.open.read().iter().find(|c| c.id == id).copied()
    }

    /// Conversación nueva. Si la actual está sin estrenar se aprovecha, con lo que hubiera escrito.
    pub fn start(mut self, link: ChatLink) {
        let mut now = *self.current.peek();
        if now.messages.peek().is_empty() {
            now.link.set(link);
            return;
        }
        let chat = OpenChat::new(new_id(), String::new(), link, Vec::new());
        self.open.write().push(chat);
        self.current.set(chat);
    }

    pub fn select(mut self, id: u64) {
        let open = self.open.peek().iter().find(|c| c.id == id).copied();
        let chat = match open.map(Ok).unwrap_or_else(|| read(id)) {
            Ok(chat) => chat,
            Err(e) => return self.problem.set(Some(e)),
        };
        if open.is_none() {
            self.open.write().push(chat);
        }
        self.problem.set(None);
        self.current.set(chat);
    }

    /// Guarda la conversación, salvo la respuesta que aún se esté escribiendo.
    pub fn save(self, mut chat: OpenChat) {
        let messages: Vec<Message> =
            chat.messages.peek().iter().filter(|m| m.status != MessageStatus::Streaming).cloned().collect();
        if messages.is_empty() {
            return;
        }
        if chat.title.peek().is_empty() {
            chat.title.set(title_from(&messages));
        }
        let saved = Saved { id: chat.id, title: chat.title.peek().clone(), link: chat.link.peek().clone(), messages };
        self.store(&saved);
    }

    /// Quita un mensaje del usuario y todo lo posterior. Devuelve su texto.
    pub fn rewind(mut self, mut chat: OpenChat, id: &str) -> Option<String> {
        let auto_title = *chat.title.peek() == title_from(&chat.messages.peek());
        let text = cut_from(&mut chat.messages.write(), id)?;
        chat.agent.forget();
        if auto_title {
            chat.title.set(String::new());
        }
        if !chat.messages.peek().is_empty() {
            self.save(chat);
            return Some(text);
        }
        let removed = path(chat.id).and_then(|p| match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        });
        self.problem.set(removed.err().map(|e| format!("No se pudo quitar el mensaje guardado: {e}")));
        self.list.write().retain(|m| m.id != chat.id);
        Some(text)
    }

    fn store(mut self, saved: &Saved) {
        let result = path(saved.id).and_then(|path| {
            let json = serde_json::to_string(saved).map_err(|e| e.to_string())?;
            crate::settings::write_json_atomic(&path, &json)
        });
        self.problem.set(result.err().map(|e| format!("No se pudo guardar la conversación: {e}")));
        let mut list = self.list.write();
        list.retain(|m| m.id != saved.id);
        list.push(saved.meta());
        sort(&mut list);
    }

    pub fn rename(mut self, id: u64, title: &str) {
        let title = shorten(title);
        if title.is_empty() {
            return;
        }
        if let Some(mut chat) = self.open.peek().iter().find(|c| c.id == id).copied() {
            chat.title.set(title);
            return self.save(chat);
        }
        match read_saved(id) {
            Ok(mut saved) => {
                saved.title = title;
                self.store(&saved);
            }
            Err(e) => self.problem.set(Some(e)),
        }
    }

    pub fn set_link(self, mut chat: OpenChat, link: ChatLink) {
        chat.link.set(link);
        self.save(chat);
    }

    /// Borra la conversación del disco. No se puede deshacer.
    pub fn delete(mut self, id: u64) {
        if let Err(e) = path(id).and_then(|p| std::fs::remove_file(p).map_err(|e| e.to_string())) {
            return self.problem.set(Some(format!("No se pudo eliminar la conversación: {e}")));
        }
        let open = self.open.peek().iter().find(|c| c.id == id).copied();
        if let Some(mut chat) = open {
            if let Some(task) = chat.task.write().take() {
                task.cancel();
            }
            chat.agent.dismiss();
        }
        self.list.write().retain(|m| m.id != id);
        self.open.write().retain(|c| c.id != id);
        if self.current.peek().id == id {
            let chat = OpenChat::new(new_id(), String::new(), ChatLink::General, Vec::new());
            self.open.write().push(chat);
            self.current.set(chat);
        }
    }
}

/// Obtiene el contexto [`Chats`]; si la app no lo provee, crea uno.
pub fn use_chats() -> Chats {
    match try_use_context::<Chats>() {
        Some(c) => c,
        None => use_context_provider(Chats::new),
    }
}

fn new_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let next = |last: u64| now.max(last + 1);
    let last = LAST.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |l| Some(next(l))).unwrap_or_default();
    next(last)
}

fn dir() -> Option<PathBuf> {
    crate::settings::get_kyo_data_dir().map(|d| d.join("chats"))
}

fn path(id: u64) -> Result<PathBuf, String> {
    dir().map(|d| d.join(format!("{id}.json"))).ok_or_else(|| "No se encontró la carpeta de datos del usuario".into())
}

fn parse(raw: &str) -> Result<Saved, String> {
    serde_json::from_str(raw).map_err(|e| format!("La conversación está dañada: {e}"))
}

fn read_saved(id: u64) -> Result<Saved, String> {
    let raw = std::fs::read_to_string(path(id)?).map_err(|e| format!("No se pudo abrir la conversación: {e}"))?;
    parse(&raw)
}

fn read(id: u64) -> Result<OpenChat, String> {
    read_saved(id).map(|s| OpenChat::new(s.id, s.title, s.link, s.messages))
}

fn read_all(dir: &Path) -> Vec<ChatMeta> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| parse(&std::fs::read_to_string(e.path()).ok()?).ok())
        .map(|s| s.meta())
        .collect()
}

fn sort(list: &mut [ChatMeta]) {
    list.sort_by_key(|m| std::cmp::Reverse((m.updated_at, m.id)));
}

fn cut_from(messages: &mut Vec<Message>, id: &str) -> Option<String> {
    let at = messages.iter().position(|m| m.id == id && m.role == Role::User)?;
    messages.drain(at..).next().map(|m| m.content)
}

fn title_from(messages: &[Message]) -> String {
    let first = messages.iter().find(|m| m.role == Role::User).map(|m| shorten(&m.content));
    first.filter(|t| !t.is_empty()).unwrap_or_else(|| "Conversación".into())
}

fn shorten(text: &str) -> String {
    const MAX: usize = 60;
    let line = text.trim().lines().next().unwrap_or_default().trim();
    if line.chars().count() <= MAX {
        return line.to_string();
    }
    let cut: String = line.chars().take(MAX).collect();
    // Sin partir la última palabra, salvo que sea larguísima.
    let end = cut.rfind(' ').filter(|i| *i > MAX / 2).unwrap_or(cut.len());
    format!("{}…", cut[..end].trim_end())
}

/// Tramo de fechas con el que se agrupa el historial.
pub fn period(updated_at: u64) -> &'static str {
    let Some(date) = local_time(updated_at).map(|t| t.date_naive()) else { return "Anteriores" };
    match (chrono::Local::now().date_naive() - date).num_days() {
        ..=0 => "Hoy",
        1 => "Ayer",
        2..=7 => "Últimos 7 días",
        8..=30 => "Últimos 30 días",
        _ => "Anteriores",
    }
}

pub fn local_time(secs: u64) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::DateTime::from_timestamp(secs as i64, 0).map(|t| t.with_timezone(&chrono::Local))
}

/// Selector de lo que trata la conversación.
#[component]
pub fn LinkPicker(chat: OpenChat) -> Element {
    let chats = use_chats();
    let cloud = crate::dashboard::use_kyo_cloud();
    let locals = use_memo(local_projects);
    let current = chat.link.read().clone();
    let mut locals = locals.read().clone();
    let mut remote = cloud_links(&cloud);
    // La actual siempre aparece, aunque no haya conexión o ya no esté registrada.
    let key = current.key();
    if current != ChatLink::General && !locals.iter().chain(&remote).any(|l| l.key() == key) {
        if current.is_local() { &mut locals } else { &mut remote }.push(current);
    }
    let all: Vec<ChatLink> = locals.iter().chain(&remote).cloned().collect();
    rsx! {
        select {
            class: "md-select ai-picker",
            aria_label: "Tema de la conversación",
            title: "Vincula este chat a un proyecto local o a un espacio o bóveda de Kyō Web",
            disabled: *chat.is_generating.read(),
            onchange: move |e| {
                let link = all.iter().find(|l| l.key() == e.value()).cloned().unwrap_or_default();
                chats.set_link(chat, link);
            },
            option { value: "general", selected: key == "general", "General" }
            for (label, group) in [("Proyectos locales", locals), ("Kyō Web", remote)] {
                if !group.is_empty() {
                    optgroup { key: "{label}", label,
                        for l in group {
                            option { key: "{l.key()}", value: "{l.key()}", selected: l.key() == key,
                                if matches!(l, ChatLink::Vault { .. }) { "Bóveda: {l.name()}" } else { "{l.name()}" }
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

    #[test]
    fn saved_chats_survive_a_round_trip() {
        let mut failed = Message::new(Role::Assistant, "", MessageStatus::Error("sin red".into()));
        failed.timestamp = 7;
        let link = ChatLink::Space { id: "s1".into(), name: "Genesis".into() };
        let saved = Saved { id: 5, title: "Hola".into(), link, messages: vec![Message::user("Hola"), failed] };
        let back = parse(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(back.messages, saved.messages);
        assert_eq!(back.meta(), ChatMeta { id: 5, title: "Hola".into(), link: saved.link, updated_at: 7 });
        assert!(parse("{").is_err());
    }

    #[test]
    fn titles_come_from_the_first_question() {
        assert_eq!(title_from(&[Message::user("  Resume esto\ny esto")]), "Resume esto");
        let long = title_from(&[Message::user("palabra ".repeat(20))]);
        assert!(long.ends_with("palabra…") && long.chars().count() <= 61, "{long}");
        assert!(shorten(&"ñ".repeat(100)).ends_with("ñ…"));
    }

    #[test]
    fn cutting_keeps_only_what_came_before() {
        let mut messages: Vec<Message> = vec![
            Message::user("uno"),
            Message::new(Role::Assistant, "respuesta", MessageStatus::Sent),
            Message::user("dos"),
            Message::new(Role::Assistant, "otra", MessageStatus::Sent),
        ];
        let (reply, second) = (messages[1].id.clone(), messages[2].id.clone());
        assert_eq!(cut_from(&mut messages, &reply), None);
        assert_eq!(cut_from(&mut messages, &second).as_deref(), Some("dos"));
        assert_eq!(messages.len(), 2);
        assert_eq!(cut_from(&mut messages, &second), None);
    }

    #[test]
    fn ids_never_repeat() {
        let ids: std::collections::HashSet<u64> = (0..100).map(|_| new_id()).collect();
        assert_eq!(ids.len(), 100);
    }

    #[test]
    #[cfg(windows)]
    fn the_same_folder_is_one_project() {
        assert_eq!(ChatLink::folder(r"\\?\V:\Proyectos\Kyo").key(), ChatLink::folder("v:/proyectos/kyo/").key());
        assert_eq!(ChatLink::folder(r"\\?\V:\Proyectos\Kyo").name(), "Kyo");
    }
}
