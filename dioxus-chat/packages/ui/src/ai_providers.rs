//! Modelos de IA con la API key del usuario: guardado, panel de Configuración, selector y chat directo.
//!
//! Las claves se guardan cifradas en `<datos de Kyo>/ai_providers.json` y solo viajan al proveedor.

use crate::chat::{trigger_auto_scroll, Message, MessageStatus, Role};
use crate::models::IsSettingsOpen;
use crate::settings::{
    decrypt_token_from_storage, encrypt_token_for_storage, get_kyo_data_dir, sanitize_token, write_json_atomic,
    SettingsTab,
};
use dioxus::prelude::*;
use kyo_harness::claude::DEFAULT_MODEL;
use kyo_harness::{
    Message as ModelMessage, ProviderAccount, ProviderError, ProviderKind, StreamChunk, TurnRequest, TurnStop,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

static STORE: GlobalSignal<Store> = Signal::global(Store::load);

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Store {
    accounts: Vec<Saved>,
    /// `None`: la IA de Kyō.
    chat: Option<ProviderKind>,
    /// `None`: Claude, con las credenciales del equipo si no hay clave guardada.
    agent: Option<ProviderKind>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    kind: ProviderKind,
    /// Cifrada con DPAPI en Windows. Vacía si el servidor no pide clave.
    key: String,
    #[serde(default)]
    base_url: String,
    /// Vacío mientras el usuario no haya elegido uno.
    #[serde(default)]
    model: String,
}

impl Store {
    fn path() -> Option<PathBuf> {
        get_kyo_data_dir().map(|d| d.join("ai_providers.json"))
    }

    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn get(&self, kind: ProviderKind) -> Option<&Saved> {
        self.accounts.iter().find(|a| a.kind == kind)
    }

    /// Modelo elegido de un proveedor listo para usarse.
    fn ready(&self, kind: ProviderKind) -> Option<ModelChoice> {
        let saved = self.get(kind).filter(|a| !a.model.is_empty())?;
        Some(ModelChoice { kind, model: saved.model.clone() })
    }
}

/// Aplica un cambio y lo guarda; si no se puede guardar, no se aplica.
fn update(change: impl FnOnce(&mut Store)) -> Result<(), String> {
    let mut next = STORE.peek().clone();
    change(&mut next);
    let path = Store::path().ok_or("No se encontró la carpeta de datos del usuario")?;
    let json = serde_json::to_string_pretty(&next).map_err(|e| e.to_string())?;
    write_json_atomic(&path, &json)?;
    *STORE.write() = next;
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelChoice {
    pub kind: ProviderKind,
    pub model: String,
}

impl std::fmt::Display for ModelChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} · {}", self.kind.label(), self.model)
    }
}

/// Modelo del chat, o `None` para la IA de Kyō.
pub fn chat_choice() -> Option<ModelChoice> {
    let store = STORE.read();
    store.chat.and_then(|k| store.ready(k))
}

pub fn agent_choice() -> ModelChoice {
    let store = STORE.read();
    store
        .agent
        .and_then(|k| store.ready(k))
        .or_else(|| store.ready(ProviderKind::Claude))
        .unwrap_or_else(|| ModelChoice { kind: ProviderKind::Claude, model: DEFAULT_MODEL.into() })
}

/// Datos de conexión de un proveedor. Claude puede ir sin clave guardada.
pub fn account(kind: ProviderKind) -> Result<ProviderAccount, String> {
    let store = STORE.peek();
    let Some(saved) = store.get(kind) else {
        return match kind {
            ProviderKind::Claude => Ok(ProviderAccount { kind, key: String::new(), base_url: String::new() }),
            _ => Err(format!("Falta la API key de {}. Añádela en Configuración → Modelos de IA.", kind.label())),
        };
    };
    let key = decrypt_token_from_storage(&saved.key);
    if key.is_empty() && !saved.key.is_empty() {
        return Err(format!(
            "No se pudo descifrar la API key de {}. Quítala y vuelve a añadirla en Configuración → Modelos de IA.",
            kind.label()
        ));
    }
    Ok(ProviderAccount { kind, key, base_url: saved.base_url.clone() })
}

pub fn describe_provider(e: &ProviderError) -> String {
    match e {
        ProviderError::Auth(detail) => format!(
            "El proveedor no aceptó las credenciales. Revisa la API key en Configuración → Modelos de IA. Detalle: {detail}"
        ),
        other => other.to_string(),
    }
}

/// Chat directo con el proveedor: sin herramientas ni datos de la cuenta de Kyō.
/// Soltar el futuro (botón Detener) corta la petición.
pub async fn stream_direct(
    choice: ModelChoice,
    history: Vec<ModelMessage>,
    target_id: String,
    mut messages: Signal<Vec<Message>>,
) -> Result<(), String> {
    const SYSTEM: &str = "Eres Kyō, el asistente de Kyo Desktop. Responde en el idioma del usuario. En este chat no \
        tienes herramientas ni acceso a los espacios, bóvedas o archivos del usuario: si los necesitas, pide que \
        pegue aquí el contenido.";
    let provider = account(choice.kind)?.connect(&choice.model).map_err(|e| describe_provider(&e))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let on_chunk = move |chunk| {
        if let StreamChunk::Text(text) = chunk {
            let _ = tx.send(text);
        }
    };
    let mut append = |text: &str| {
        if let Some(m) = messages.write().iter_mut().find(|m| m.id == target_id) {
            m.content.push_str(text);
        }
        trigger_auto_scroll();
    };
    let request = TurnRequest { system: SYSTEM, tools: &[], messages: &history };
    let turn = provider.turn(request, &on_chunk);
    tokio::pin!(turn);
    let result = loop {
        tokio::select! {
            biased;
            Some(text) = rx.recv() => append(&text),
            result = &mut turn => break result,
        }
    };
    while let Ok(text) = rx.try_recv() {
        append(&text);
    }
    let reply = result.map_err(|e| describe_provider(&e))?;
    match reply.stop {
        TurnStop::MaxTokens => append("\n\n*(La respuesta era demasiado larga y se cortó.)*"),
        TurnStop::Refusal => return Err("El modelo rechazó esta petición.".into()),
        TurnStop::Other(s) => return Err(format!("El modelo se detuvo: {s}")),
        _ if reply.message.blocks.is_empty() => return Err("El modelo devolvió una respuesta vacía.".into()),
        _ => {}
    }
    if let Some(m) = messages.write().iter_mut().find(|m| m.id == target_id) {
        m.status = MessageStatus::Sent;
    }
    Ok(())
}

/// Conversación visible del chat, sin las respuestas fallidas ni la que se está generando.
pub fn direct_history(messages: &[Message]) -> Vec<ModelMessage> {
    messages
        .iter()
        .filter(|m| m.status == MessageStatus::Sent && !m.content.trim().is_empty())
        .filter_map(|m| match m.role {
            Role::User => Some(ModelMessage::user(m.content.clone())),
            Role::Assistant => {
                let text = kyo_harness::Block::Text { text: m.content.clone() };
                Some(ModelMessage::assistant(vec![text], None))
            }
            Role::System(_) => None,
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
pub enum ModelSlot {
    Chat,
    Agent,
}

/// Selector de modelo entre los proveedores conectados.
#[component]
pub fn ModelPicker(slot: ModelSlot, disabled: bool) -> Element {
    let settings_open = try_use_context::<IsSettingsOpen>();
    let settings_tab = try_use_context::<Signal<Option<SettingsTab>>>();
    let current = match slot {
        ModelSlot::Chat => chat_choice(),
        ModelSlot::Agent => Some(agent_choice()),
    };
    let store = STORE.read();
    let mut options: Vec<ModelChoice> = ProviderKind::ALL.into_iter().filter_map(|k| store.ready(k)).collect();
    if slot == ModelSlot::Agent && !options.iter().any(|o| o.kind == ProviderKind::Claude) {
        // Sin clave guardada se usan las credenciales del equipo.
        options.push(ModelChoice { kind: ProviderKind::Claude, model: DEFAULT_MODEL.into() });
    }
    drop(store);

    rsx! {
        select {
            class: "md-select ai-picker",
            aria_label: "Modelo de IA",
            title: "Modelo de IA",
            disabled,
            onchange: move |e| {
                let kind = ProviderKind::from_id(&e.value());
                let saved = update(|s| match slot {
                    ModelSlot::Chat => s.chat = kind,
                    ModelSlot::Agent => s.agent = kind,
                });
                if let Err(e) = saved {
                    eprintln!("[Modelos de IA] {e}");
                }
            },
            if slot == ModelSlot::Chat {
                option { value: "", selected: current.is_none(), "IA de Kyō" }
            }
            for o in options {
                option {
                    key: "{o.kind.id()}",
                    value: o.kind.id(),
                    selected: current.as_ref().is_some_and(|c| c.kind == o.kind),
                    "{o}"
                }
            }
        }
        if let (Some(open), Some(tab)) = (settings_open, settings_tab) {
            button {
                class: "dk-btn dk-btn-secondary dk-btn-xs",
                title: "Conectar Google Gemini, OpenAI, Claude, NEAR AI u otro servidor con tu API key",
                onclick: move |_| {
                    let (mut open, mut tab) = (open.0, tab);
                    tab.set(Some(SettingsTab::AiModels));
                    open.set(true);
                },
                "Modelos…"
            }
        }
    }
}

/// Pestaña «Modelos de IA» de Configuración.
#[component]
pub fn AiModelsPanel() -> Element {
    rsx! {
        div { class: "space-y-4",
            p { class: "dk-muted",
                "Usa tus propias API keys en el Chat y en el Agente. Se guardan cifradas en este equipo y solo se envían "
                "al proveedor, que te cobra el uso según sus tarifas."
            }
            for kind in ProviderKind::ALL {
                ProviderCard { key: "{kind.id()}", kind }
            }
        }
    }
}

fn keys_page(kind: ProviderKind) -> Option<(&'static str, &'static str)> {
    match kind {
        ProviderKind::Gemini => Some(("Obtener clave en Google AI Studio", "https://aistudio.google.com/apikey")),
        ProviderKind::OpenAi => Some(("Obtener clave en OpenAI", "https://platform.openai.com/api-keys")),
        ProviderKind::Claude => Some(("Obtener clave en Claude Console", "https://platform.claude.com/settings/keys")),
        ProviderKind::NearAi => Some(("Obtener clave en NEAR AI Cloud", "https://cloud.near.ai/dashboard/organizations")),
        ProviderKind::Compatible => None,
    }
}

/// Comprueba la clave contra el proveedor y la guarda. Devuelve los modelos y, si los hay, un aviso.
async fn connect(kind: ProviderKind, key: String, base_url: String) -> Result<(Vec<String>, Option<String>), String> {
    let key = sanitize_token(&key);
    if key.is_empty() && kind != ProviderKind::Compatible {
        return Err("Pega tu API key.".into());
    }
    let account = ProviderAccount { kind, key, base_url: base_url.trim().to_string() };
    // Valida la dirección antes de tocar la red.
    account.connect("").map_err(|e| e.to_string())?;
    let (models, warning) = match account.models().await {
        Ok(models) => (models, None),
        Err(ProviderError::Auth(e)) => return Err(format!("El proveedor rechazó la clave: {e}")),
        // Hay servidores compatibles que no publican su lista.
        Err(e) if kind == ProviderKind::Compatible => {
            (Vec::new(), Some(format!("Guardado, pero no se pudo leer la lista de modelos: {e}")))
        }
        Err(e) => return Err(e.to_string()),
    };
    let encrypted = encrypt_token_for_storage(&account.key);
    if cfg!(windows) && !encrypted.is_empty() && !encrypted.starts_with("dpapi:") {
        return Err("Windows no pudo cifrar la clave; no se guardó.".into());
    }
    let model = if kind == ProviderKind::Claude { DEFAULT_MODEL.to_string() } else { String::new() };
    update(|s| {
        s.accounts.retain(|a| a.kind != kind);
        s.accounts.push(Saved { kind, key: encrypted, base_url: account.base_url, model });
    })?;
    Ok((models, warning))
}

#[component]
fn ProviderCard(kind: ProviderKind) -> Element {
    let mut key = use_signal(String::new);
    let mut base_url = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut models = use_signal(Vec::<String>::new);
    let mut problem = use_signal(|| None::<String>);
    let saved = STORE.read().get(kind).cloned();
    let input_id = format!("ai-key-{}", kind.id());
    let model_id = format!("ai-model-{}", kind.id());

    // Al abrir la pestaña con la cuenta ya conectada, trae la lista actual de modelos.
    use_future(move || async move {
        if STORE.peek().get(kind).is_none() {
            return;
        }
        busy.set(true);
        match account(kind) {
            Ok(a) => match a.models().await {
                Ok(list) => models.set(list),
                Err(e) => problem.set(Some(describe_provider(&e))),
            },
            Err(e) => problem.set(Some(e)),
        }
        busy.set(false);
    });

    let submit = move || {
        if *busy.peek() {
            return;
        }
        busy.set(true);
        problem.set(None);
        spawn(async move {
            let (typed, url) = (key.peek().clone(), base_url.peek().clone());
            match connect(kind, typed, url).await {
                Ok((list, warning)) => {
                    models.set(list);
                    problem.set(warning);
                    key.set(String::new());
                }
                Err(e) => problem.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let mut submit_key = submit;
    let mut submit_click = submit;
    let mut set_model = move |model: String| {
        let result = update(|s| {
            if let Some(a) = s.accounts.iter_mut().find(|a| a.kind == kind) {
                a.model = model.trim().to_string();
            }
        });
        problem.set(result.err());
    };

    rsx! {
        section { class: "p-4 rounded-xl bg-zinc-950/60 border border-zinc-800 ai-card",
            div { class: "ai-card-head",
                h3 { class: "font-semibold text-zinc-200 text-xs", "{kind.label()}" }
                match &saved {
                    Some(s) if s.model.is_empty() => rsx! { span { class: "dk-chip", "Elige un modelo" } },
                    Some(_) => rsx! { span { class: "dk-chip dk-chip-ok", "Conectado" } },
                    None => rsx! {},
                }
                if *busy.read() {
                    span { class: "md-spinner", role: "status", aria_label: "Conectando" }
                }
                if saved.is_some() {
                    button {
                        class: "dk-btn dk-btn-danger dk-btn-xs ai-card-end",
                        disabled: *busy.read(),
                        title: "Borra la clave de este equipo; sigue siendo válida en el proveedor",
                        onclick: move |_| {
                            let result = update(|s| {
                                s.accounts.retain(|a| a.kind != kind);
                                if s.chat == Some(kind) { s.chat = None; }
                                if s.agent == Some(kind) { s.agent = None; }
                            });
                            models.write().clear();
                            problem.set(result.err());
                        },
                        "Quitar"
                    }
                } else if let Some((label, url)) = keys_page(kind) {
                    button {
                        class: "dk-btn dk-btn-ghost dk-btn-xs ai-card-end",
                        onclick: move |_| crate::dashboard::open_in_browser(url),
                        "{label}"
                    }
                }
            }
            if let Some(s) = &saved {
                if !s.base_url.is_empty() {
                    p { class: "dk-muted", "{s.base_url}" }
                }
                div { class: "ai-row",
                    label { class: "dk-label", r#for: "{model_id}", "Modelo" }
                    if models.read().is_empty() {
                        input {
                            id: "{model_id}",
                            class: "dashboard-input dk-input-plain",
                            placeholder: "Identificador del modelo",
                            spellcheck: "false",
                            value: "{s.model}",
                            onchange: move |e| set_model(e.value()),
                        }
                    } else {
                        select {
                            id: "{model_id}",
                            class: "md-select ai-model",
                            onchange: move |e| set_model(e.value()),
                            if s.model.is_empty() {
                                option { value: "", selected: true, "Elige un modelo…" }
                            } else if !models.read().contains(&s.model) {
                                option { value: "{s.model}", selected: true, "{s.model}" }
                            }
                            for m in models.read().iter() {
                                option { key: "{m}", value: "{m}", selected: *m == s.model, "{m}" }
                            }
                        }
                    }
                }
            } else {
                if kind == ProviderKind::Compatible {
                    p { class: "dk-muted", "OpenRouter, Groq, Ollama, LM Studio y otros con el formato de OpenAI." }
                    input {
                        class: "dashboard-input dk-input-plain",
                        aria_label: "Dirección del servidor",
                        placeholder: "https://openrouter.ai/api/v1 o http://localhost:11434/v1",
                        spellcheck: "false",
                        value: "{base_url}",
                        oninput: move |e| base_url.set(e.value()),
                    }
                }
                div { class: "ai-row",
                    input {
                        id: "{input_id}",
                        r#type: "password",
                        class: "dashboard-input dk-input-plain",
                        aria_label: "API key de {kind.label()}",
                        placeholder: if kind == ProviderKind::Compatible { "API key (vacía si no hace falta)" } else { "Pega tu API key" },
                        autocomplete: "off",
                        spellcheck: "false",
                        value: "{key}",
                        oninput: move |e| key.set(e.value()),
                        onkeydown: move |e: KeyboardEvent| {
                            if e.key() == Key::Enter {
                                submit_key();
                            }
                        },
                    }
                    button {
                        class: "dk-btn dk-btn-primary dk-btn-sm",
                        disabled: *busy.read(),
                        onclick: move |_| submit_click(),
                        "Conectar"
                    }
                }
            }
            if let Some(p) = problem.read().as_ref() {
                p { class: "dk-field-error", role: "alert", "{p}" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_skips_failures() {
        let mut failed = Message::user("x");
        failed.role = Role::Assistant;
        failed.status = MessageStatus::Error("fallo".into());
        let mut answer = Message::user("respuesta");
        answer.role = Role::Assistant;
        let chat = [Message::user("uno"), answer, failed, Message::user("dos"), Message::assistant_streaming()];
        let history = direct_history(&chat);
        let texts: Vec<String> = history.iter().map(|m| m.text()).collect();
        assert_eq!(texts, ["uno", "respuesta", "dos"]);
    }

    #[test]
    fn only_providers_with_a_model_are_offered() {
        let raw = r#"{"accounts":[{"kind":"gemini","key":"k"},{"kind":"open_ai","key":"k","model":"m"}],"chat":"gemini"}"#;
        let store: Store = serde_json::from_str(raw).unwrap();
        assert!(store.ready(ProviderKind::Gemini).is_none());
        assert_eq!(store.ready(ProviderKind::OpenAi).unwrap().to_string(), "OpenAI · m");
    }
}
