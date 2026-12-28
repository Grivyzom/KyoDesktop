//! Chat con un modelo propio (API key): el mismo agente que la vista «Agente», sobre la carpeta personal o la
//! del proyecto al que esté vinculada la conversación.

use crate::agent_view::{add_kyo_tools, pretty, ApprovalCard, PendingApproval, PendingCredentials, UiApprover, UiMessage, UiPrompter};
use crate::ai_providers::{account, describe_provider, ModelChoice};
use crate::chat::{Message, MessageStatus, ToolCall};
use crate::chats::ChatLink;
use crate::credential_card::CredentialCard;
use crate::permission_mode::{ModeControl, ModeSlot};
use dioxus::core::ScopeId;
use dioxus::prelude::*;
use kyo_harness::agent::{chat_prompt, ChatScope};
use kyo_harness::tools::{browser_tools, computer_tools, sources_in, web_search, web_tools, WEB_SEARCH};
use kyo_harness::usage::Origin;
use kyo_harness::{
    Agent, AgentError, AgentEvent, AgentOptions, CancellationToken, Decision, Message as ModelMessage, ModeSwitch, ProviderAccount,
    ProviderError, ProviderKind, Session, Source, StopCause, ToolContext, ToolRegistry, Workspace,
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

struct Live {
    agent: Agent,
    events: mpsc::UnboundedSender<UiMessage>,
    inbox: mpsc::UnboundedReceiver<UiMessage>,
    account: ProviderAccount,
    model: String,
    link: ChatLink,
    tools: bool,
    /// Mensajes visibles que el agente ya conoce. Si el chat no coincide (se limpió, se reintentó…),
    /// se empieza otro a partir de lo que se ve.
    known: usize,
}

#[derive(Clone, Copy, PartialEq)]
pub struct ChatAgent {
    pub mode: ModeControl,
    live: Signal<Option<Live>>,
    pending: Signal<Option<PendingApproval>>,
    credentials: Signal<Option<PendingCredentials>>,
}

impl ChatAgent {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            mode: ModeControl::new(ModeSlot::Chat),
            live: Signal::new_in_scope(None, ScopeId::ROOT),
            pending: Signal::new_in_scope(None, ScopeId::ROOT),
            credentials: Signal::new_in_scope(None, ScopeId::ROOT),
        }
    }

    /// Espera un permiso o un inicio de sesión del usuario.
    pub fn needs_user(&self) -> bool {
        self.pending.read().is_some() || self.credentials.read().is_some()
    }

    /// Retira lo que se estuviera preguntando; soltar la respuesta equivale a rechazar.
    pub fn dismiss(mut self) {
        self.pending.set(None);
        self.credentials.set(None);
    }

    /// Olvida lo hablado: el siguiente mensaje parte de lo que se vea en el chat.
    pub fn forget(mut self) {
        self.dismiss();
        self.live.set(None);
    }

    /// Responde al último mensaje de `history`. Soltar el futuro (botón Detener) detiene al agente y
    /// los comandos que tenga en marcha.
    pub async fn reply(
        mut self,
        choice: ModelChoice,
        link: ChatLink,
        mut history: Vec<ModelMessage>,
        target_id: String,
        messages: Signal<Vec<Message>>,
    ) -> Result<(), String> {
        let account = account(choice.kind)?;
        let visible = history.len();
        let prompt = history.pop().ok_or("No hay ningún mensaje que responder")?.text();
        let existing = self.live.write().take();
        let mut live = match existing {
            Some(l) if l.account == account && l.model == choice.model && l.link == link && l.known + 1 == visible => l,
            _ => connect(&account, &choice.model, &link, &history, true, self.mode.switch()).await?,
        };
        let any_model = matches!(account.kind, ProviderKind::Compatible | ProviderKind::NearAi);
        let mut target = Target { id: target_id, messages, new_paragraph: false };
        let result = loop {
            let (back, result) = self.run(live, &prompt, &mut target).await?;
            live = back;
            match &result {
                // Muchos modelos de servidores compatibles (p. ej. Ollama) no admiten herramientas.
                Err(e) if live.tools && any_model && rejects_tools(e) => {
                    live = connect(&account, &choice.model, &link, &history, false, self.mode.switch()).await?;
                }
                _ => break result,
            }
        };
        match result {
            Ok(StopCause::Done) if target.is_empty() => return Err("El modelo devolvió una respuesta vacía.".into()),
            Ok(StopCause::Done | StopCause::Cancelled) => {}
            Ok(StopCause::MaxTokens) => target.append("\n\n(La respuesta era demasiado larga y se cortó.)"),
            Ok(StopCause::TurnLimit) => target.append("\n\n(Se alcanzó el límite de pasos. Escribe «continúa» para seguir.)"),
            Ok(StopCause::Refusal) => return Err("El modelo rechazó esta petición.".into()),
            Ok(StopCause::Other(s)) => return Err(format!("El modelo se detuvo: {s}")),
            Err(AgentError::Provider(e)) => return Err(describe_provider(&e)),
            Err(e) => return Err(e.to_string()),
        }
        target.finish();
        live.known = visible + 1;
        self.live.set(Some(live));
        Ok(())
    }

    async fn run(
        self,
        live: Live,
        prompt: &str,
        target: &mut Target,
    ) -> Result<(Live, Result<StopCause, AgentError>), String> {
        let Live { mut agent, events, mut inbox, account, model, link, tools, known } = live;
        let cancel = CancellationToken::new();
        let _stop_on_drop = cancel.clone().drop_guard();
        let (sink, prompt) = (events.clone(), prompt.to_string());
        // El agente corre fuera del hilo de la interfaz.
        let mut work = tokio::spawn(async move {
            let on_event = Arc::new(move |e| {
                let _ = sink.send(UiMessage::Event(e));
            });
            let result = agent.run(&prompt, on_event, cancel).await;
            (agent, result)
        });
        let done = loop {
            tokio::select! {
                biased;
                Some(message) = inbox.recv() => self.receive(message, target),
                done = &mut work => break done,
            }
        };
        while let Ok(message) = inbox.try_recv() {
            self.receive(message, target);
        }
        self.dismiss();
        let (agent, result) = done.map_err(|e| format!("El agente falló: {e}"))?;
        Ok((Live { agent, events, inbox, account, model, link, tools, known }, result))
    }

    fn receive(mut self, message: UiMessage, target: &mut Target) {
        match message {
            UiMessage::Approval(request, reply) => self.pending.set(Some(PendingApproval { request, reply })),
            UiMessage::Credentials(request, reply) => self.credentials.set(Some(PendingCredentials { request, reply })),
            UiMessage::Event(event) => target.receive(event),
        }
    }
}

/// Mensaje del chat en el que se escribe la respuesta.
struct Target {
    id: String,
    messages: Signal<Vec<Message>>,
    /// Hubo herramientas desde el último texto.
    new_paragraph: bool,
}

impl Target {
    fn update(&mut self, change: impl FnOnce(&mut Message)) {
        if let Some(m) = self.messages.write().iter_mut().find(|m| m.id == self.id) {
            change(m);
        }
    }

    fn append(&mut self, text: &str) {
        let split = std::mem::take(&mut self.new_paragraph);
        self.update(|m| {
            if split && !m.content.is_empty() {
                m.content.push_str("\n\n");
            }
            m.content.push_str(text);
        });
    }

    fn is_empty(&self) -> bool {
        let messages = self.messages.peek();
        messages.iter().any(|m| m.id == self.id && m.content.trim().is_empty())
    }

    fn receive(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(t) => self.append(&t),
            AgentEvent::ToolStarted { id, name, summary, input } => {
                self.new_paragraph = true;
                let label = if summary.is_empty() { name.clone() } else { summary };
                let args = pretty(&input);
                self.update(|m| m.tool_calls.push(ToolCall { id, tool: name, name: label, args, output: None, is_error: false }));
            }
            AgentEvent::ToolFinished { id, output, is_error } => {
                self.update(|m| {
                    let mut found = Vec::new();
                    // El último: algunos proveedores repiten identificadores entre turnos.
                    if let Some(t) = m.tool_calls.iter_mut().rev().find(|t| t.id == id && t.output.is_none()) {
                        if t.tool == WEB_SEARCH && !is_error {
                            found = sources_in(&output);
                        }
                        t.output = Some(output);
                        t.is_error = is_error;
                    }
                    for source in found {
                        if !m.sources.iter().any(|s| s.url == source.url) {
                            m.sources.push(source);
                        }
                    }
                });
            }
            AgentEvent::Progress(_) | AgentEvent::ReplyFinished { .. } | AgentEvent::Usage(_) => {}
        }
    }

    fn finish(&mut self) {
        self.update(|m| m.status = MessageStatus::Sent);
    }
}

fn rejects_tools(e: &AgentError) -> bool {
    let AgentError::Provider(ProviderError::Other(text)) = e else { return false };
    let text = text.to_lowercase();
    text.contains("tool") && (text.contains("support") || text.contains("no endpoints"))
}

const NO_TOOLS: &str = "Eres Kyō, el asistente de Kyo Desktop. Responde en el idioma del usuario. El modelo elegido no \
    admite herramientas, así que no tienes internet ni acceso al equipo: si hacen falta, dilo y sugiere elegir otro modelo \
    en Configuración → Modelos de IA.";

async fn connect(
    account: &ProviderAccount,
    model: &str,
    link: &ChatLink,
    history: &[ModelMessage],
    tools: bool,
    mode: ModeSwitch,
) -> Result<Live, String> {
    let provider = crate::usage_view::connect(account, model, Origin::Chat)?;
    let folder = match link {
        ChatLink::Project { root, .. } => PathBuf::from(root),
        _ => std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .ok_or("No se encontró tu carpeta personal")?,
    };
    let workspace = Workspace::open(folder)?;
    let (events, inbox) = mpsc::unbounded_channel();
    let mut registry = ToolRegistry::default();
    if tools {
        registry = ToolRegistry::local();
        if !link.is_local() {
            registry = registry.ask_before_reading();
        }
        if matches!(link, ChatLink::Space { .. } | ChatLink::Vault { .. }) {
            add_kyo_tools(&mut registry).await?;
        }
        for tool in web_tools(Arc::new(UiPrompter(events.clone()))) {
            registry.add(tool);
        }
        for tool in browser_tools().into_iter().chain(computer_tools()) {
            registry.add(tool);
        }
        if let Some(tool) = web_search(provider.clone()) {
            registry.add(tool);
        }
    }
    let about = match link {
        ChatLink::Space { id, name } => format!("el espacio «{name}» (id {id})"),
        ChatLink::Vault { id, name } => format!("la bóveda «{name}» (id {id})"),
        _ => String::new(),
    };
    let scope = match link {
        ChatLink::General => ChatScope::General,
        ChatLink::Project { name, .. } => ChatScope::Project(name),
        _ => ChatScope::Kyo(&about),
    };
    let system = if tools { chat_prompt(&workspace, &registry, scope) } else { NO_TOOLS.to_string() };
    let mut session = Session::in_memory(system);
    for message in history {
        session.push(message.clone())?;
    }
    let approver = Arc::new(UiApprover(events.clone()));
    let options = AgentOptions { mode, ..Default::default() };
    let agent = Agent::new(provider, registry, approver, ToolContext::new(workspace), session, options);
    Ok(Live { agent, events, inbox, account: account.clone(), model: model.into(), link: link.clone(), tools, known: 0 })
}

/// Permisos y formularios de acceso que el agente del chat tiene pendientes.
#[component]
pub fn ChatPrompts(agent: ChatAgent) -> Element {
    let ChatAgent { mut pending, mut credentials, .. } = agent;
    let approval = pending.read().as_ref().map(|p| p.request.clone());
    let sign_in = credentials.read().as_ref().map(|p| p.request.clone());
    rsx! {
        if let Some(request) = approval {
            div { class: "ch-column ch-prompts",
                ApprovalCard {
                    request,
                    on_decide: move |d: Decision| {
                        if let Some(p) = pending.write().take() {
                            let _ = p.reply.send(d);
                        }
                    },
                }
            }
        }
        if let Some(request) = sign_in {
            CredentialCard {
                request,
                on_done: move |c| {
                    if let Some(p) = credentials.write().take() {
                        let _ = p.reply.send(c);
                    }
                },
            }
        }
    }
}

/// Páginas en las que se apoya una búsqueda. Los proveedores exigen mostrarlas con su enlace.
#[component]
pub fn SourceLinks(sources: Vec<Source>) -> Element {
    rsx! {
        div { class: "ch-sources",
            span { class: "ch-time", "Fuentes" }
            for s in sources {
                button {
                    key: "{s.url}",
                    class: "dk-btn dk-btn-secondary dk-btn-xs",
                    title: "{s.url}",
                    onclick: move |_| crate::dashboard::open_in_browser(&s.url),
                    "{s.title}"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tool_errors_trigger_the_fallback() {
        let err = |t: &str| AgentError::Provider(ProviderError::Other(t.into()));
        assert!(rejects_tools(&err("registry.ollama.ai/library/x does not support tools (400)")));
        assert!(!rejects_tools(&err("model not found (404)")));
    }
}
