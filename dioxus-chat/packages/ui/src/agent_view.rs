//! Vista «Agente»: interfaz del harness (`kyo-harness`) sobre una carpeta local.
//!
//! El estado vive en el contexto de la app, así que el agente sigue trabajando al cambiar de vista.

use crate::ai_providers::{account, agent_choice, describe_provider, ModelChoice, ModelPicker, ModelSlot};
use crate::credential_card::CredentialCard;
use crate::message_actions::{before_draft, focus_end, CopyButton, UserMessage};
use crate::permission_mode::{ModeBar, ModeControl, ModeSlot};
use async_trait::async_trait;
use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use kyo_harness::mcp::{McpClient, TokenSource};
use kyo_harness::tools::{browser_tools, computer_tools, sources_in, web_search, web_tools, WEB_SEARCH};
use kyo_harness::usage::Origin;
use kyo_harness::{
    Agent, AgentError, AgentEvent, AgentOptions, ApprovalRequest, Approver, Block, CancellationToken,
    CredentialPrompter, CredentialRequest, Credentials, Decision, ModeSwitch, ProviderError, Risk, Role as MsgRole,
    Session, SessionSummary, StopCause, ToolContext,
    ToolRegistry, Usage, Workspace as Folder,
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, PartialEq)]
enum Item {
    /// `at`: su posición en la sesión guardada; `None` si no llegó a enviarse.
    User { text: String, at: Option<usize> },
    Assistant(String),
    Progress(String),
    Tool { id: String, name: String, summary: String, input: String, output: Option<String>, is_error: bool },
    Note { text: String, is_error: bool },
}

pub(crate) enum UiMessage {
    Event(AgentEvent),
    Approval(ApprovalRequest, oneshot::Sender<Decision>),
    Credentials(CredentialRequest, oneshot::Sender<Option<Credentials>>),
}

pub(crate) struct PendingApproval {
    pub request: ApprovalRequest,
    pub reply: oneshot::Sender<Decision>,
}

pub(crate) struct PendingCredentials {
    pub request: CredentialRequest,
    pub reply: oneshot::Sender<Option<Credentials>>,
}

pub(crate) struct UiPrompter(pub mpsc::UnboundedSender<UiMessage>);

#[async_trait]
impl CredentialPrompter for UiPrompter {
    async fn request(&self, request: CredentialRequest) -> Option<Credentials> {
        let (tx, rx) = oneshot::channel();
        self.0.send(UiMessage::Credentials(request, tx)).ok()?;
        rx.await.ok().flatten()
    }
}

pub(crate) struct UiApprover(pub mpsc::UnboundedSender<UiMessage>);

#[async_trait]
impl Approver for UiApprover {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        let (tx, rx) = oneshot::channel();
        if self.0.send(UiMessage::Approval(request, tx)).is_err() {
            return Decision::Deny;
        }
        // Sin respuesta (p. ej. se cerró la vista) no se ejecuta nada.
        rx.await.unwrap_or(Decision::Deny)
    }
}

struct AccountToken;

#[async_trait]
impl TokenSource for AccountToken {
    async fn token(&self) -> Result<String, String> {
        crate::oauth::ensure_fresh_account_token(false).await.map(|(_, token)| token)
    }
}

/// Sesión abierta: el agente y el canal por el que habla con la interfaz.
struct Live {
    agent: Agent,
    events: mpsc::UnboundedSender<UiMessage>,
    inbox: mpsc::UnboundedReceiver<UiMessage>,
}

#[derive(Clone, Copy)]
pub struct AgentState {
    folder: Signal<Option<PathBuf>>,
    mode: ModeControl,
    use_kyo_tools: Signal<bool>,
    items: Signal<Vec<Item>>,
    /// Lo que hay escrito en el cuadro de texto.
    draft: Signal<String>,
    /// El último elemento de texto todavía está recibiendo contenido.
    streaming: Signal<bool>,
    running: Signal<bool>,
    pending: Signal<Option<PendingApproval>>,
    credentials: Signal<Option<PendingCredentials>>,
    usage: Signal<Usage>,
    /// `None` mientras trabaja (lo tiene la tarea) o si aún no hay sesión.
    live: Signal<Option<Live>>,
    resume: Signal<Option<PathBuf>>,
    /// Modelo de la sesión abierta: no cambia hasta empezar otra.
    model: Signal<Option<ModelChoice>>,
    cancel: Signal<CancellationToken>,
}

impl AgentState {
    pub fn new() -> Self {
        Self {
            folder: Signal::new(last_folder()),
            mode: ModeControl::new(ModeSlot::Agent),
            use_kyo_tools: Signal::new(false),
            items: Signal::new(Vec::new()),
            draft: Signal::new(String::new()),
            streaming: Signal::new(false),
            running: Signal::new(false),
            pending: Signal::new(None),
            credentials: Signal::new(None),
            usage: Signal::new(Usage::default()),
            live: Signal::new(None),
            resume: Signal::new(None),
            model: Signal::new(None),
            cancel: Signal::new(CancellationToken::new()),
        }
    }

    pub fn is_running(&self) -> bool {
        *self.running.read()
    }

    pub fn needs_approval(&self) -> bool {
        self.pending.read().is_some() || self.credentials.read().is_some()
    }

    fn reset(mut self) {
        self.items.write().clear();
        self.live.set(None);
        self.resume.set(None);
        self.model.set(None);
        self.usage.set(Usage::default());
        self.streaming.set(false);
    }

    fn open_folder(mut self, folder: PathBuf) {
        self.reset();
        if let Ok(dir) = data_dir() {
            // Solo es una comodidad: si falla, se vuelve a elegir la próxima vez.
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join(LAST_FOLDER), folder.to_string_lossy().as_bytes());
        }
        self.folder.set(Some(folder));
    }

    /// Abre una sesión guardada desde fuera de la vista. Mientras el agente trabaja no cambia de sesión.
    pub fn open_saved(self, session: &SessionSummary) {
        if self.is_open(session) || *self.running.peek() {
            return;
        }
        self.open_folder(PathBuf::from(&session.workspace));
        self.open_session(session.path.clone());
    }

    pub fn is_open(&self, session: &SessionSummary) -> bool {
        self.resume.read().as_ref() == Some(&session.path)
    }

    fn open_session(mut self, path: PathBuf) {
        match Session::load(&path) {
            Ok(session) => {
                self.reset();
                self.items.set(items_from(&session));
                let header = &session.header;
                self.model.set(Some(ModelChoice { kind: header.provider, model: header.model.clone() }));
                self.resume.set(Some(path));
            }
            Err(e) => self.note(e, true),
        }
    }

    fn note(mut self, text: impl Into<String>, is_error: bool) {
        self.items.write().push(Item::Note { text: text.into(), is_error });
    }

    fn decide(mut self, decision: Decision) {
        if let Some(p) = self.pending.write().take() {
            let _ = p.reply.send(decision);
        }
    }

    /// `None`: el usuario prefiere no darlas.
    fn give_credentials(mut self, given: Option<Credentials>) {
        if let Some(p) = self.credentials.write().take() {
            let _ = p.reply.send(given);
        }
    }

    fn stop(mut self) {
        self.cancel.peek().cancel();
        self.pending.set(None);
        self.credentials.set(None);
    }

    /// Detiene al agente, si trabaja, y espera a que suelte la sesión.
    async fn halt(self) {
        if *self.running.peek() {
            self.stop();
        }
        while *self.running.peek() {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    }

    /// Quita un mensaje del usuario y todo lo posterior, también de la sesión guardada. Devuelve su texto.
    fn rewind(mut self, index: usize) -> Option<String> {
        let (text, at) = cut_point(&self.items.peek(), index)?;
        let path = self.resume.peek().clone();
        if let (Some(path), Some(at)) = (path, at) {
            // El siguiente mensaje reanuda la sesión desde el disco.
            self.live.set(None);
            if let Err(e) = Session::load(&path).and_then(|mut s| s.truncate(at)) {
                self.note(e, true);
                return None;
            }
            if at == 0 {
                self.resume.set(None);
            }
        }
        self.items.write().truncate(index);
        // La barra lateral relee las sesiones cuando cambia.
        self.running.set(false);
        Some(text)
    }

    fn undo(mut self, index: usize) {
        spawn_forever(async move {
            self.halt().await;
            let Some(text) = self.rewind(index) else { return };
            if self.items.peek().is_empty() {
                // Vuelve a ser una sesión nueva: se puede elegir modelo.
                self.reset();
            }
            let restored = before_draft(text, &self.draft.peek());
            self.draft.set(restored);
            focus_end(".ch-composer .ch-input");
        });
    }

    fn edit(self, index: usize, text: String) {
        spawn_forever(async move {
            self.halt().await;
            if self.rewind(index).is_some() {
                self.send(text);
            }
        });
    }

    fn send(mut self, prompt: String) {
        let Some(folder) = self.folder.peek().clone() else { return };
        if *self.running.peek() || prompt.trim().is_empty() {
            return;
        }
        self.running.set(true);
        self.items.write().push(Item::User { text: prompt.clone(), at: None });
        let cancel = CancellationToken::new();
        self.cancel.set(cancel.clone());
        let existing = self.live.write().take();
        let resume = self.resume.peek().clone();
        let use_kyo = *self.use_kyo_tools.peek();
        let current = self.model.peek().clone();
        let model = current.unwrap_or_else(agent_choice);
        self.model.set(Some(model.clone()));
        let mode = self.mode.switch();

        spawn_forever(async move {
            let live = match existing {
                Some(l) => Ok(l),
                None => tokio::select! {
                    _ = cancel.cancelled() => Err("Detenido.".to_string()),
                    l = connect(folder, resume, use_kyo, model, mode) => l,
                },
            };
            let Live { mut agent, events, mut inbox } = match live {
                Ok(l) => l,
                Err(e) => {
                    self.note(e, true);
                    if self.resume.peek().is_none() {
                        // Aún no hay sesión: se puede elegir otro modelo.
                        self.model.set(None);
                    }
                    self.running.set(false);
                    return;
                }
            };
            let position = agent.session().messages().len();
            if let Some(Item::User { at, .. }) = self.items.write().last_mut() {
                *at = Some(position);
            }
            let sink = events.clone();
            // El agente corre fuera del hilo de la interfaz.
            let mut work = tokio::spawn(async move {
                let result = agent
                    .run(&prompt, Arc::new(move |e| { let _ = sink.send(UiMessage::Event(e)); }), cancel)
                    .await;
                (agent, result)
            });
            let finished = loop {
                tokio::select! {
                    biased;
                    Some(message) = inbox.recv() => self.receive(message),
                    done = &mut work => break done,
                }
            };
            while let Ok(message) = inbox.try_recv() {
                self.receive(message);
            }
            self.pending.set(None);
            self.credentials.set(None);
            self.streaming.set(false);
            match finished {
                Ok((agent, result)) => {
                    self.resume.set(agent.session().path().map(Into::into));
                    // Sin acceso, la sesión se reanuda desde el disco para tomar la clave corregida.
                    if !matches!(result, Err(AgentError::Provider(ProviderError::Auth(_)))) {
                        self.live.set(Some(Live { agent, events, inbox }));
                    }
                    if let Some((text, is_error)) = describe(&result) {
                        self.note(text, is_error);
                    }
                }
                // La sesión está en disco: el siguiente mensaje la reanuda.
                Err(e) => self.note(format!("El agente falló: {e}"), true),
            }
            self.running.set(false);
            scroll_to_end();
        });
    }

    fn receive(mut self, message: UiMessage) {
        match message {
            UiMessage::Approval(request, reply) => {
                // Si ya se pidió parar, soltar `reply` equivale a rechazar.
                if !self.cancel.peek().is_cancelled() {
                    self.pending.set(Some(PendingApproval { request, reply }));
                }
            }
            UiMessage::Credentials(request, reply) => {
                if !self.cancel.peek().is_cancelled() {
                    self.credentials.set(Some(PendingCredentials { request, reply }));
                }
            }
            UiMessage::Event(event) => match event {
                AgentEvent::TextDelta(t) => self.append(t, false),
                AgentEvent::Progress(t) => self.append(t, true),
                AgentEvent::ReplyFinished { .. } => self.streaming.set(false),
                AgentEvent::Usage(u) => *self.usage.write() += u,
                AgentEvent::ToolStarted { id, name, summary, input } => {
                    self.streaming.set(false);
                    self.items.write().push(Item::Tool {
                        id,
                        name,
                        summary,
                        input: pretty(&input),
                        output: None,
                        is_error: false,
                    });
                }
                AgentEvent::ToolFinished { id, output, is_error } => finish_tool(&mut self.items.write(), &id, output, is_error),
            },
        }
        scroll_to_end();
    }

    fn append(mut self, text: String, progress: bool) {
        let streaming = *self.streaming.peek();
        let mut items = self.items.write();
        match items.last_mut() {
            Some(Item::Assistant(t)) if streaming && !progress => t.push_str(&text),
            Some(Item::Progress(t)) if streaming && progress => t.push_str(&text),
            _ => items.push(if progress { Item::Progress(text) } else { Item::Assistant(text) }),
        }
        drop(items);
        if !streaming {
            self.streaming.set(true);
        }
    }
}

impl Default for AgentState {
    fn default() -> Self {
        Self::new()
    }
}

/// Crea (o reanuda) la sesión sobre la carpeta.
async fn connect(
    folder: PathBuf,
    resume: Option<PathBuf>,
    use_kyo: bool,
    choice: ModelChoice,
    mode: ModeSwitch,
) -> Result<Live, String> {
    let workspace = Folder::open(&folder)?;
    let session = match resume {
        Some(path) => Session::load(&path)?,
        None => {
            let system = kyo_harness::agent::system_prompt(&workspace);
            Session::create(&sessions_dir()?, &workspace.display_root(), choice.kind, &choice.model, system)
        }
    };
    let provider = crate::usage_view::connect(&account(choice.kind)?, &choice.model, Origin::Agent)?;
    let mut tools = ToolRegistry::local();
    if use_kyo {
        add_kyo_tools(&mut tools).await?;
    }
    let (events, inbox) = mpsc::unbounded_channel();
    for tool in web_tools(Arc::new(UiPrompter(events.clone()))) {
        tools.add(tool);
    }
    for tool in browser_tools().into_iter().chain(computer_tools()) {
        tools.add(tool);
    }
    if let Some(tool) = web_search(provider.clone()) {
        tools.add(tool);
    }
    let agent = Agent::new(
        provider,
        tools,
        Arc::new(UiApprover(events.clone())),
        ToolContext::new(workspace),
        session,
        AgentOptions { mode, ..Default::default() },
    );
    Ok(Live { agent, events, inbox })
}

/// Herramientas de la cuenta de Kyō (espacios, bóvedas, tareas).
pub(crate) async fn add_kyo_tools(tools: &mut ToolRegistry) -> Result<(), String> {
    let (server, _) = crate::oauth::ensure_fresh_account_token(false).await?;
    let url = format!("{}/api/v1/mcp", server.trim_end_matches('/'));
    let client = McpClient::connect(url, Arc::new(AccountToken))
        .await
        .map_err(|e| format!("No se pudieron cargar las herramientas de Kyō: {e}"))?;
    for tool in client.tools("kyo_").await? {
        tools.add(tool);
    }
    Ok(())
}

const LAST_FOLDER: &str = "last_folder.txt";

fn last_folder() -> Option<PathBuf> {
    let path = std::fs::read_to_string(data_dir().ok()?.join(LAST_FOLDER)).ok()?;
    Some(PathBuf::from(path.trim())).filter(|p| p.is_dir())
}

fn data_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or("No se encontró la carpeta de datos del usuario")?;
    Ok(base.join("kyo").join("harness"))
}

fn sessions_dir() -> Result<PathBuf, String> {
    data_dir().map(|d| d.join("sessions"))
}

/// Todas las sesiones del agente, con la fecha de su última actividad (segundos Unix).
pub fn saved_sessions() -> Vec<(SessionSummary, u64)> {
    let Ok(dir) = sessions_dir() else { return Vec::new() };
    let touched = |s: &SessionSummary| {
        let modified = std::fs::metadata(&s.path).and_then(|m| m.modified()).ok()?;
        modified.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs())
    };
    Session::list(&dir).into_iter().map(|s| { let t = touched(&s).unwrap_or(s.created_at); (s, t) }).collect()
}

fn sessions_for(folder: &std::path::Path) -> Vec<SessionSummary> {
    let (Ok(dir), Ok(ws)) = (sessions_dir(), Folder::open(folder)) else { return Vec::new() };
    let root = ws.display_root();
    Session::list(&dir).into_iter().filter(|s| s.workspace == root).take(5).collect()
}

/// Texto del mensaje del usuario en `index` y desde dónde cortar la sesión guardada para quitarlo.
fn cut_point(items: &[Item], index: usize) -> Option<(String, Option<usize>)> {
    let Some(Item::User { text, .. }) = items.get(index) else { return None };
    // Si no llegó a enviarse, el corte es el primer mensaje posterior que sí.
    let at = items[index..].iter().find_map(|i| match i {
        Item::User { at, .. } => *at,
        _ => None,
    });
    Some((text.clone(), at))
}

fn finish_tool(items: &mut [Item], tool_id: &str, text: String, failed: bool) {
    let found = items.iter_mut().rev().find_map(|i| match i {
        Item::Tool { id, output, is_error, .. } if id == tool_id => Some((output, is_error)),
        _ => None,
    });
    if let Some((output, is_error)) = found {
        *output = Some(text);
        *is_error = failed;
    }
}

fn items_from(session: &Session) -> Vec<Item> {
    // Solo para los nombres: aquí no se ejecuta nada.
    let mut labels = ToolRegistry::local();
    for tool in web_tools(Arc::new(UiPrompter(mpsc::unbounded_channel().0))) {
        labels.add(tool);
    }
    for tool in browser_tools().into_iter().chain(computer_tools()) {
        labels.add(tool);
    }
    let mut items = Vec::new();
    for (at, message) in session.messages().iter().enumerate() {
        for block in &message.blocks {
            match block {
                Block::Text { text } if message.role == MsgRole::User => {
                    items.push(Item::User { text: text.clone(), at: Some(at) })
                },
                Block::Text { text } => items.push(Item::Assistant(text.clone())),
                Block::ToolUse { id, name, input } => items.push(Item::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: labels.get(name).map_or_else(|| name.clone(), |t| t.summary(input)),
                    input: pretty(input),
                    output: None,
                    is_error: false,
                }),
                Block::ToolResult { tool_use_id, content, is_error } => {
                    finish_tool(&mut items, tool_use_id, content.clone(), *is_error)
                }
            }
        }
    }
    items
}

pub(crate) fn pretty(value: &serde_json::Value) -> String {
    match value.as_object() {
        // Los textos largos (código, comandos) se leen mejor sin escapar.
        Some(map) => map
            .iter()
            .map(|(k, v)| match v.as_str() {
                Some(s) if s.contains('\n') => format!("{k}:\n{s}"),
                Some(s) => format!("{k}: {s}"),
                None => format!("{k}: {v}"),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => value.to_string(),
    }
}

fn describe(result: &Result<StopCause, AgentError>) -> Option<(String, bool)> {
    let (text, is_error) = match result {
        Ok(StopCause::Done) => return None,
        Ok(StopCause::Cancelled) => ("Detenido. La respuesta a medias no se guardó.".into(), false),
        Ok(StopCause::TurnLimit) => ("Se alcanzó el límite de pasos. Escribe «continúa» para seguir.".into(), false),
        Ok(StopCause::MaxTokens) => ("La respuesta era demasiado larga y se cortó.".into(), true),
        Ok(StopCause::Refusal) => ("El modelo rechazó esta petición; la respuesta no se guardó.".into(), true),
        Ok(StopCause::Other(s)) => (format!("El modelo se detuvo: {s}"), true),
        Err(AgentError::Provider(e)) => (describe_provider(e), true),
        Err(e) => (e.to_string(), true),
    };
    Some((text, is_error))
}

fn scroll_to_end() {
    // Solo si el usuario ya estaba cerca del final, para no interrumpir su lectura.
    let _ = document::eval(
        "requestAnimationFrame(() => { const e = document.getElementById('agent-scroll'); \
         if (e && e.scrollHeight - e.scrollTop - e.clientHeight < 240) e.scrollTop = e.scrollHeight; });",
    );
}

#[component]
pub fn AgentView() -> Element {
    let state = use_context::<AgentState>();
    let mut input = state.draft;
    let mut use_kyo_tools = state.use_kyo_tools;
    let folder = state.folder.read().clone();
    let running = *state.running.read();
    let items = state.items.read();
    let started = !items.is_empty();
    let last_user = items.iter().rposition(|i| matches!(i, Item::User { .. }));
    let usage = *state.usage.read();
    let recent = use_memo(move || {
        // Se recalcula al cambiar de carpeta o al vaciar la conversación.
        match (state.folder.read().as_ref(), state.items.read().is_empty()) {
            (Some(f), true) => sessions_for(f),
            _ => Vec::new(),
        }
    });

    let pick = move |_| {
        spawn(async move {
            if let Some(h) = rfd::AsyncFileDialog::new().set_title("Carpeta de trabajo del agente").pick_folder().await {
                state.open_folder(h.path().to_path_buf());
            }
        });
    };
    let mut submit = move || {
        if !*state.running.peek() && !input.peek().trim().is_empty() {
            let text = std::mem::take(&mut *input.write());
            state.send(text);
        }
    };

    rsx! {
        div { class: "ch-root",
            header { class: "dk-topbar",
                div { class: "flex items-center gap-3",
                    h1 { class: "dk-topbar-title", "Agente" }
                    if running {
                        span { class: "dk-status-pill dk-status-info",
                            span { class: "dk-dot dk-dot-current animate-pulse" }
                            if state.pending.read().is_some() {
                                "Espera tu permiso"
                            } else if state.credentials.read().is_some() {
                                "Espera que inicies sesión"
                            } else {
                                "Trabajando…"
                            }
                        }
                    }
                }
                div { class: "ch-header-actions",
                    if usage.output_tokens > 0 {
                        span { class: "ch-time", title: "Tokens de entrada (de ellos, en caché) y de salida",
                            "{usage.prompt_tokens()} ({usage.cached_input_tokens}) → {usage.output_tokens}"
                        }
                    }
                    if let Some(m) = state.model.read().as_ref() {
                        span { class: "ch-time", title: "Modelo de esta sesión; para cambiarlo, empieza otra", "{m}" }
                    } else {
                        ModelPicker { slot: ModelSlot::Agent, disabled: running }
                    }
                    if let Some(f) = &folder {
                        button {
                            class: "dk-btn dk-btn-secondary dk-btn-xs",
                            title: "{f.display()}",
                            disabled: running,
                            onclick: pick,
                            {f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| f.display().to_string())}
                        }
                    }
                    if started {
                        button {
                            class: "dk-btn dk-btn-secondary dk-btn-xs",
                            disabled: running,
                            onclick: move |_| state.reset(),
                            "Nueva sesión"
                        }
                    }
                }
            }

            main { id: "agent-scroll", class: "ch-scroll",
                if folder.is_none() {
                    div { class: "ch-empty",
                        h2 { "¿En qué carpeta trabajamos?" }
                        p { "El agente lee, edita y ejecuta comandos en tu equipo. Lo que lea se envía al proveedor del modelo que elijas." }
                        button { class: "dk-btn dk-btn-primary", onclick: pick, "Elegir carpeta" }
                    }
                } else if !started {
                    div { class: "ch-empty",
                        h2 { "¿Qué hacemos?" }
                        label { class: "ag-check",
                            input {
                                r#type: "checkbox",
                                checked: *use_kyo_tools.read(),
                                onchange: move |e| use_kyo_tools.set(e.checked()),
                            }
                            "Incluir las herramientas de Kyō (espacios, bóvedas, tareas)"
                        }
                        if !recent.read().is_empty() {
                            div { class: "ag-recent",
                                span { class: "ch-time", "Sesiones recientes" }
                                for s in recent.read().iter().cloned() {
                                    button {
                                        key: "{s.path.display()}",
                                        class: "dk-btn dk-btn-secondary dk-btn-sm",
                                        onclick: move |_| state.open_session(s.path.clone()),
                                        "{s.title}"
                                    }
                                }
                            }
                        }
                    }
                } else {
                    div { class: "ch-column ch-thread",
                        for (i, item) in items.iter().enumerate() {
                            if let Item::User { text, .. } = item {
                                UserMessage {
                                    key: "{i}",
                                    text: text.clone(),
                                    is_last: last_user == Some(i),
                                    on_undo: move |_| state.undo(i),
                                    on_edit: move |text| state.edit(i, text),
                                }
                            } else {
                                ItemView {
                                    key: "{i}",
                                    item: item.clone(),
                                    // Lo que el agente va contando entre herramientas no lleva botón.
                                    can_copy: match items.get(i + 1) {
                                        None => !running,
                                        next => matches!(next, Some(Item::User { .. } | Item::Note { .. })),
                                    },
                                }
                            }
                        }
                        if running && !*state.streaming.read() && !state.needs_approval() {
                            div { class: "ch-thinking",
                                span { class: "dk-dot dk-dot-info animate-pulse" }
                                "Trabajando…"
                            }
                        }
                    }
                }
            }

            footer { class: "ch-dock",
                div { class: "ch-column",
                    if let Some(p) = state.pending.read().as_ref() {
                        ApprovalCard { request: p.request.clone(), on_decide: move |d| state.decide(d) }
                    }
                    if let Some(p) = state.credentials.read().as_ref() {
                        CredentialCard { request: p.request.clone(), on_done: move |c| state.give_credentials(c) }
                    }
                    ModeBar { control: state.mode }
                    div { class: "ch-composer",
                        textarea {
                            class: "ch-input",
                            rows: "1",
                            aria_label: "Mensaje para el agente",
                            placeholder: if folder.is_some() { "Describe la tarea…" } else { "Elige una carpeta para empezar" },
                            disabled: folder.is_none(),
                            value: "{input}",
                            oninput: move |e| input.set(e.value()),
                            onkeydown: move |e: KeyboardEvent| {
                                if e.key() == Key::Enter && !e.modifiers().shift() && !e.is_composing() {
                                    e.prevent_default();
                                    submit();
                                }
                            },
                        }
                        if running {
                            button { class: "dk-btn dk-btn-danger dk-btn-sm", onclick: move |_| state.stop(), "Detener" }
                        } else {
                            button {
                                class: "dk-btn dk-btn-primary dk-btn-sm",
                                disabled: folder.is_none() || input.read().trim().is_empty(),
                                onclick: move |_| submit(),
                                "Enviar"
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn ItemView(item: Item, can_copy: bool) -> Element {
    match item {
        // Lo pinta `UserMessage`.
        Item::User { .. } => rsx! {},
        Item::Assistant(text) => {
            let html = crate::markdown::markdown_to_safe_html(&text);
            rsx! {
                div { class: "ch-assistant",
                    div { class: "ch-assistant-body kyo-prose", dangerous_inner_html: "{html}" }
                    if can_copy {
                        div { class: "ch-acts", CopyButton { text } }
                    }
                }
            }
        }
        Item::Progress(text) => rsx! { p { class: "ag-progress", "{text}" } },
        Item::Note { text, is_error } => rsx! {
            p { class: if is_error { "ag-note is-error" } else { "ag-note" }, role: "status", "{text}" }
        },
        Item::Tool { name, summary, input, output, is_error, .. } => {
            let sources = match &output {
                Some(o) if name == WEB_SEARCH && !is_error => sources_in(o),
                _ => Vec::new(),
            };
            let (dot, label) = match (&output, is_error) {
                (None, _) => ("ag-dot is-busy animate-pulse", "En curso"),
                (Some(_), true) => ("ag-dot is-error", "Falló"),
                (Some(_), false) => ("ag-dot is-ok", "Hecho"),
            };
            rsx! {
                details { class: "ag-tool",
                    summary {
                        span { class: dot, title: label, aria_label: label, role: "img" }
                        code { "{summary}" }
                    }
                    pre { "{input}" }
                    if let Some(o) = output { pre { "{o}" } }
                }
                if !sources.is_empty() {
                    crate::chat_agent::SourceLinks { sources }
                }
            }
        }
    }
}

#[component]
pub(crate) fn ApprovalCard(request: ApprovalRequest, on_decide: EventHandler<Decision>) -> Element {
    let control = request.tool.starts_with("browser_") || request.tool.starts_with("computer_");
    // Las demás tocan archivos.
    let acts = control || request.tool == "run_command" || request.tool.starts_with("kyo_");
    let title = match request.risk {
        Risk::Sensitive if acts => "Esta acción puede tener consecuencias. ¿Permitir?",
        Risk::Sensitive => "Toca un archivo sensible. ¿Permitir?",
        Risk::Execute => "¿Permitir esta ejecución?",
        Risk::ReadPrivate => "¿Permitir leer tus archivos?",
        _ => "¿Permitir este cambio?",
    };
    let detail = pretty(&request.input);
    rsx! {
        section { class: "ag-approval", role: "alertdialog", aria_label: title,
            strong { "{title}" }
            code { "{request.tool}" }
            // Los datos de estas herramientas son números de elemento: solos no dicen qué se va a hacer.
            if control {
                p { "{request.summary}" }
            }
            pre { "{detail}" }
            if let Some(reason) = &request.reason {
                p { "{reason}" }
            }
            p { class: "ag-cred-note", "«Permitir en esta sesión» cubre: {request.grant_covers}." }
            div { class: "ag-approval-actions",
                button { class: "dk-btn dk-btn-primary dk-btn-sm", onclick: move |_| on_decide.call(Decision::Allow), "Permitir" }
                button {
                    class: "dk-btn dk-btn-secondary dk-btn-sm",
                    onclick: move |_| on_decide.call(Decision::AllowForSession),
                    "Permitir en esta sesión"
                }
                button { class: "dk-btn dk-btn-danger dk-btn-sm", onclick: move |_| on_decide.call(Decision::Deny), "Rechazar" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cut_skips_messages_that_were_never_sent() {
        let user = |text: &str, at| Item::User { text: text.into(), at };
        let items = [user("a", Some(0)), Item::Assistant("b".into()), user("sin red", None), user("c", Some(2))];
        assert_eq!(cut_point(&items, 0), Some(("a".into(), Some(0))));
        assert_eq!(cut_point(&items, 1), None);
        assert_eq!(cut_point(&items, 2), Some(("sin red".into(), Some(2))));
        assert_eq!(cut_point(&items[..3], 2), Some(("sin red".into(), None)));
        assert_eq!(cut_point(&items, 9), None);
    }
}
